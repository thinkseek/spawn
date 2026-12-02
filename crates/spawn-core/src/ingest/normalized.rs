//! The event an engine line gives ([`Normalized`]) and the text helpers
//! every reader shares: a content value's text, a block's type, a keyed
//! event.

use serde_json::Value;

use crate::event::EventKind;

/// Maximum characters kept from engine error text.
const MAX_ERROR_CHARS: usize = 2000;

/// Maximum characters kept in a completed tool's redacted output preview.
pub const MAX_OUTPUT_PREVIEW_CHARS: usize = 2000;

/// Maximum characters fed into redaction before cutting to
/// [`MAX_OUTPUT_PREVIEW_CHARS`] so large outputs stay bounded while secrets
/// spanning the preview boundary are still redacted whole.
const MAX_REDACT_WINDOW_CHARS: usize = MAX_OUTPUT_PREVIEW_CHARS * 4;

/// Normalized engine event.
#[derive(Debug, Clone, PartialEq)]
pub struct Normalized {
    /// Unified event.
    pub kind: EventKind,
    /// Producer key for idempotent appends.
    pub source_event_id: Option<String>,
}

fn truncate(text: &str) -> String {
    text.chars().take(MAX_ERROR_CHARS).collect()
}

/// Truncate `text` to at most `max_chars` characters, appending `'…'` when
/// shortened (either from the end or because the input was already cut).
fn cut_chars(text: &str, max_chars: usize, already_cut: bool) -> String {
    if let Some((nth_byte, _)) = text.char_indices().nth(max_chars) {
        let end = text
            .char_indices()
            .nth(max_chars.saturating_sub(1))
            .map_or(nth_byte, |(i, _)| i);
        let mut out = text[..end].to_string();
        out.push('…');
        out
    } else if already_cut {
        let mut out = if text.chars().count() >= max_chars {
            let end = text
                .char_indices()
                .nth(max_chars.saturating_sub(1))
                .map_or(text.len(), |(i, _)| i);
            text[..end].to_string()
        } else {
            text.to_string()
        };
        out.push('…');
        out
    } else {
        text.to_string()
    }
}

/// Build a bounded, redacted preview of tool output text. Returns `None` if
/// empty after trimming whitespace.
pub(crate) fn output_preview_str(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (window, source_cut) = match trimmed.char_indices().nth(MAX_REDACT_WINDOW_CHARS) {
        Some((byte_idx, _)) => (&trimmed[..byte_idx], true),
        None => (trimmed, false),
    };
    let redacted = crate::redact::redact(window);
    let redacted = redacted.trim();
    if redacted.is_empty() {
        return None;
    }
    Some(cut_chars(redacted, MAX_OUTPUT_PREVIEW_CHARS, source_cut))
}

/// Extract a bounded, redacted preview from a JSON tool output value.
pub(crate) fn output_preview_of(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => output_preview_str(text),
        Value::Array(items) if items.is_empty() => None,
        Value::Array(_) => {
            let text = whole_text(value);
            if text.trim().is_empty() {
                output_preview_str(&value.to_string())
            } else {
                output_preview_str(&text)
            }
        }
        other => output_preview_str(&other.to_string()),
    }
}

pub(super) fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => truncate(text),
        Value::Array(blocks) => truncate(
            &blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        Value::Null => String::new(),
        other => truncate(&other.to_string()),
    }
}

pub(super) fn block_type(block: &Value) -> Option<&str> {
    block.get("type").and_then(Value::as_str)
}

pub(super) fn keyed(kind: EventKind, key: String) -> Normalized {
    Normalized {
        kind,
        source_event_id: Some(key),
    }
}

/// The whole text of a content value: a string, or its text blocks joined.
/// Not truncated, unlike [`text_of`]: what it is searched for may come late.
pub(super) fn whole_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}
