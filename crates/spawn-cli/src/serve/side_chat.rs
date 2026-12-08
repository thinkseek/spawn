//! `POST /api/sessions/<id>/side-chat`: a read-only side question about a
//! session (#618).
//!
//! The page sends a short, already-condensed context snapshot of the
//! session's timeline, the side chat's earlier turns and the new question;
//! the answer comes from the small-model endpoint `spawn serve` already
//! uses for feature-map translation (`config::feature_translate_llm_config`).
//!
//! Isolation is structural: the handler is given no database handle, no
//! command queue and no session writer, so a side chat cannot append to
//! `spawn_events`, steer, interrupt or wake the session it asks about. The
//! context and turns are credential-redacted before they leave the host,
//! and at most [`MAX_IN_FLIGHT`] asks hold a request worker at once.

use std::sync::atomic::{AtomicUsize, Ordering};

use serde::Deserialize;
use serde_json::{Value, json};
use tiny_http::{Method, Request};

use super::small_model::{llm_text, post_via_curl, redact_credentials};
use super::{AuthPrincipal, BAD_REQUEST, Shared, json_response, not_allowed, write_body};
use crate::config::{
    FeatureTranslateLlmConfig, FeatureTranslateProtocol, feature_translate_llm_config,
};

/// Longest question, in UTF-8 bytes.
pub(super) const MAX_QUESTION: usize = 2_000;
/// Longest context snapshot, in UTF-8 bytes.
pub(super) const MAX_CONTEXT: usize = 8_000;
/// Most earlier turns carried along (the page keeps the newest).
pub(super) const MAX_TURNS: usize = 4;
/// Side chats answered at once; one more is refused with 429 so the fixed
/// request workers are never all waiting on the model.
const MAX_IN_FLIGHT: usize = 2;

static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SideChatBody {
    question: String,
    context: String,
    #[serde(default)]
    turns: Vec<SideChatTurn>,
}

/// One earlier question and the answer it got.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SideChatTurn {
    pub(super) question: String,
    pub(super) answer: String,
}

/// A checked, redacted side question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SideChatAsk {
    pub(super) session_id: String,
    pub(super) question: String,
    pub(super) context: String,
    pub(super) turns: Vec<SideChatTurn>,
}

/// The body as a side question, or `(400, why)`.
pub(super) fn parse_ask(session_id: &str, raw: &[u8]) -> Result<SideChatAsk, (u16, String)> {
    let bad = |why: String| (400, format!("{BAD_REQUEST}{why}"));
    let body: SideChatBody = serde_json::from_slice(raw)
        .map_err(|error| bad(format!("the body is not a side question: {error}")))?;
    if body.question.trim().is_empty() {
        return Err(bad("the question is empty".to_string()));
    }
    if body.question.len() > MAX_QUESTION {
        return Err(bad(format!("the question is over {MAX_QUESTION} bytes")));
    }
    if body.context.len() > MAX_CONTEXT {
        return Err(bad(format!("the context is over {MAX_CONTEXT} bytes")));
    }
    if body.turns.len() > MAX_TURNS {
        return Err(bad(format!("at most {MAX_TURNS} earlier turns")));
    }
    Ok(SideChatAsk {
        session_id: session_id.to_string(),
        question: redact_credentials(body.question.trim()),
        context: redact_credentials(&body.context),
        turns: body
            .turns
            .into_iter()
            .map(|turn| SideChatTurn {
                question: redact_credentials(&turn.question),
                answer: redact_credentials(&turn.answer),
            })
            .collect(),
    })
}

const SYSTEM_PROMPT: &str = "You answer a person's side question about one agent session \
of the Spawn fleet. You are read-only: you cannot run tools, message or steer the agent, and \
nothing you say reaches the session. Answer only from the context snapshot and the earlier \
side-chat turns; say so plainly when they do not hold the answer. Be brief and concrete; reply \
in the language of the question.";

/// The chat-completion request for `ask`, in `config`'s protocol.
pub(super) fn request_body(config: &FeatureTranslateLlmConfig, ask: &SideChatAsk) -> Value {
    let mut messages = vec![json!({
        "role": "user",
        "content": format!(
            "Session {} — context snapshot (read-only):\n{}",
            ask.session_id, ask.context
        ),
    })];
    messages.push(json!({ "role": "assistant", "content": "Understood." }));
    for turn in &ask.turns {
        messages.push(json!({ "role": "user", "content": turn.question }));
        messages.push(json!({ "role": "assistant", "content": turn.answer }));
    }
    messages.push(json!({ "role": "user", "content": ask.question }));
    match config.protocol {
        FeatureTranslateProtocol::OpenAiChat => {
            messages.insert(0, json!({ "role": "system", "content": SYSTEM_PROMPT }));
            json!({ "model": config.model, "temperature": 0.2, "messages": messages })
        }
        FeatureTranslateProtocol::AnthropicMessages => json!({
            "model": config.model,
            "max_tokens": 1024,
            "temperature": 0.2,
            "system": SYSTEM_PROMPT,
            "messages": messages,
        }),
    }
}

/// Releases its in-flight slot when dropped.
struct Slot;

impl Slot {
    fn take() -> Option<Self> {
        IN_FLIGHT
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_IN_FLIGHT).then_some(n + 1)
            })
            .ok()
            .map(|_| Self)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
    }
}

/// `POST /api/sessions/<id>/side-chat`.
pub(super) fn respond(
    mut request: Request,
    session_id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<(), String> {
    if *request.method() != Method::Post {
        return request
            .respond(not_allowed("POST"))
            .map_err(|error| error.to_string());
    }
    let (status, body) = match answered(&mut request, session_id, access, shared) {
        Ok(answer) => (200, json!({ "answer": answer })),
        Err((status, error)) => (status, json!({ "error": error })),
    };
    request
        .respond(json_response(status, &body))
        .map_err(|error| error.to_string())
}

fn answered(
    request: &mut Request,
    session_id: &str,
    access: &AuthPrincipal,
    shared: &Shared,
) -> Result<String, (u16, String)> {
    let (raw, _key) = write_body(request, access, shared, "a side question")?;
    let ask = parse_ask(session_id, &raw)?;
    let config = feature_translate_llm_config().ok_or_else(|| {
        (
            503,
            "side chat needs a small-model endpoint (SPAWN_FEATURE_TRANSLATE_URL or a \
             provider key); none is configured"
                .to_string(),
        )
    })?;
    let _slot = Slot::take().ok_or_else(|| {
        (
            429,
            format!("{MAX_IN_FLIGHT} side questions are already being answered; ask again shortly"),
        )
    })?;
    let body = serde_json::to_string(&request_body(&config, &ask))
        .map_err(|error| (500, format!("encode side question: {error}")))?;
    let raw = post_via_curl(&config, &body).map_err(|error| {
        (
            502,
            format!("the model did not answer: {}", redact_credentials(&error)),
        )
    })?;
    let answer = llm_text(config.protocol, &raw).map_err(|error| (502, error))?;
    Ok(answer.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(protocol: FeatureTranslateProtocol) -> FeatureTranslateLlmConfig {
        FeatureTranslateLlmConfig {
            url: "http://127.0.0.1:9/v1".to_string(),
            model: "small".to_string(),
            api_key: None,
            protocol,
        }
    }

    #[test]
    fn side_chat_parse_accepts_question_context_and_turns_redacted() {
        let raw = br#"{"question":" why did step 3 fail? ","context":"git push https://u:hunter2@h/r token=abc","turns":[{"question":"q1","answer":"Bearer s3cret"}]}"#;
        let ask = parse_ask("s-1", raw).unwrap();
        assert_eq!(ask.session_id, "s-1");
        assert_eq!(ask.question, "why did step 3 fail?");
        assert!(!ask.context.contains("hunter2") && !ask.context.contains("abc"));
        assert_eq!(ask.turns.len(), 1);
        assert!(!ask.turns[0].answer.contains("s3cret"));
    }

    #[test]
    fn side_chat_parse_refuses_unknown_fields_blank_and_oversize() {
        // Nothing beyond the read-only snapshot: no key, mode or event.
        for raw in [
            r#"{"question":"q","context":"c","key":"k"}"#.to_string(),
            r#"{"question":"q","context":"c","mode":"steer"}"#.to_string(),
            r#"{"question":"q","context":"c","turns":[{"question":"a","answer":"b","event":"x"}]}"#
                .to_string(),
            r#"{"question":"   ","context":"c"}"#.to_string(),
            r#"{"context":"c"}"#.to_string(),
            format!(
                r#"{{"question":"{}","context":"c"}}"#,
                "q".repeat(MAX_QUESTION + 1)
            ),
            format!(
                r#"{{"question":"q","context":"{}"}}"#,
                "c".repeat(MAX_CONTEXT + 1)
            ),
            format!(
                r#"{{"question":"q","context":"c","turns":[{}]}}"#,
                [r#"{"question":"a","answer":"b"}"#; MAX_TURNS + 1].join(",")
            ),
        ] {
            let error = parse_ask("s", raw.as_bytes()).unwrap_err();
            assert_eq!(error.0, 400, "{raw}");
            assert!(error.1.starts_with(BAD_REQUEST), "{}", error.1);
        }
    }

    #[test]
    fn side_chat_request_body_is_read_only_and_ordered_for_both_protocols() {
        let ask = SideChatAsk {
            session_id: "s-9".to_string(),
            question: "now?".to_string(),
            context: "ctx".to_string(),
            turns: vec![SideChatTurn {
                question: "q1".to_string(),
                answer: "a1".to_string(),
            }],
        };
        let openai = request_body(&config(FeatureTranslateProtocol::OpenAiChat), &ask);
        let roles: Vec<&str> = openai["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            roles,
            ["system", "user", "assistant", "user", "assistant", "user"]
        );
        assert!(
            openai["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("read-only")
        );
        assert!(
            openai["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains("s-9")
        );
        assert_eq!(openai["messages"][5]["content"], "now?");
        assert!(openai.get("tools").is_none());

        let anthropic = request_body(&config(FeatureTranslateProtocol::AnthropicMessages), &ask);
        assert!(anthropic["system"].as_str().unwrap().contains("read-only"));
        let messages = anthropic["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[4]["content"], "now?");
        assert!(anthropic.get("tools").is_none());
    }

    #[test]
    fn side_chat_in_flight_slots_are_bounded_and_released() {
        let held: Vec<Slot> = std::iter::from_fn(Slot::take)
            .take(MAX_IN_FLIGHT + 1)
            .collect();
        assert_eq!(held.len(), MAX_IN_FLIGHT);
        assert!(Slot::take().is_none());
        drop(held);
        assert!(Slot::take().is_some());
    }
}
