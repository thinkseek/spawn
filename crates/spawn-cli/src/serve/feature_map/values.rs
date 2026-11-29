//! Small readers and writers the rows share: a commit as a list shows it, a
//! first line, text cut at [`TEXT_CHARS`], and the state counts.

use serde_json::{Value, json};

/// Text sent as it is; longer text is cut (the whole text is not evidence a
/// list needs, and a gate's reason or a review note can be long).
const TEXT_CHARS: usize = 600;

/// A commit as a list shows it.
pub(super) fn short(commit: &Value) -> String {
    commit
        .as_str()
        .map(|commit| commit.chars().take(12).collect())
        .unwrap_or_default()
}

/// The first line of `text`, trimmed and at most 200 characters.
pub(super) fn first_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or_default()
        .trim()
        .chars()
        .take(200)
        .collect()
}

pub(super) fn counts(features: &[Value]) -> Value {
    let count = |state: &str| {
        features
            .iter()
            .filter(|feature| feature["state"] == state)
            .count()
    };
    json!({
        "features": features.len(),
        "planned": count("planned"),
        "implemented": count("implemented"),
        "verified": count("verified"),
        "live": count("live"),
        "blocked": features.iter().filter(|feature| feature["blocked"].is_object()).count(),
        "unowned": features.iter().filter(|feature| feature["unowned"] == true).count(),
        "complete": features.iter().filter(|feature| feature["complete"] == true).count(),
    })
}

pub(super) fn state_rank(state: &Value) -> u8 {
    match state.as_str() {
        Some("planned") => 0,
        Some("implemented") => 1,
        Some("verified") => 2,
        Some("live") => 3,
        _ => 4,
    }
}

pub(super) fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// `value` as text, cut at [`TEXT_CHARS`] on a character boundary; null is
/// null.
pub(super) fn cut(value: &Value) -> Value {
    match value.as_str() {
        None => Value::Null,
        Some(text) if text.chars().count() <= TEXT_CHARS => Value::String(text.to_string()),
        Some(text) => {
            let cut: String = text.chars().take(TEXT_CHARS).collect();
            Value::String(format!("{cut}…"))
        }
    }
}
