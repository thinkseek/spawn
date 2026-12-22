//! Reading a transcript forward ([`Follow`]): the offset rule, the

use std::sync::Arc;

use super::archive_state::Archiving;
use super::stamps::rfc3339_ms;
use crate::driver::LineCursor;
use crate::id::CommandId;
use crate::port::TerminalError;
use crate::screen::ScreenState;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum Binding {
    /// Not known yet.
    #[default]
    Unbound,
    /// Known; the native session when this Bridge bound it itself, before
    Bound(Option<String>),
}

impl Binding {
    pub(super) fn resumed(resume: bool) -> Self {
        if resume {
            Self::Bound(None)
        } else {
            Self::Unbound
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum CaptureRetry {
    #[default]
    Idle,
    NextPass,
}

impl CaptureRetry {
    pub(super) const fn from_retry(retry: bool) -> Self {
        if retry { Self::NextPass } else { Self::Idle }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct Follow {
    pub(super) watch: Watching,
    pub(super) unread_since: Option<i64>,
    pub(super) capture_retry: CaptureRetry,
    pub(super) settling: Option<i64>,
    pub(super) last_capture: Option<i64>,
    pub(super) due_at: Option<i64>,
    pub(super) offset: u64,
    pub(super) cursor: LineCursor,
    pub(super) tail: Vec<u8>,
    pub(super) screen: Option<(ScreenState, i64)>,
    pub(super) seen: Option<ScreenState>,
    pub(super) first_seen: Option<i64>,
    pub(super) binding: Binding,
    pub(super) scanned_at: Option<i64>,
    pub(super) keyed_seq: Option<u64>,
    pub(super) warned: bool,
    pub(super) exit_warned: bool,
    pub(super) end_failures: u32,
    pub(super) end_tried_at: Option<i64>,
    pub(super) kill_failed_at: Option<i64>,
    pub(super) end_error: Option<String>,
    pub(super) killing: Option<Killing>,
    pub(super) stale: Option<String>,
    pub(super) commit_failed: Option<String>,
    pub(super) version: Option<String>,
    pub(super) evidence: Option<String>,
    pub(super) archiving: Archiving,
}

const FOLLOW_OVERLAP: usize = 4096;

pub(super) const SCAN_INTERVAL_MS: i64 = 2_000;

pub(super) fn typed_since(
    bytes: &[u8],
    not_before: u64,
    ours: &dyn Fn(&CommandId) -> bool,
) -> bool {
    String::from_utf8_lossy(bytes).lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line)
            .is_ok_and(|value| line_typed_since(&value, not_before, ours))
    })
}

fn line_typed_since(
    value: &serde_json::Value,
    not_before: u64,
    ours: &dyn Fn(&CommandId) -> bool,
) -> bool {
    let has_marker = |text: &str| crate::message::markers(text).iter().any(ours);
    let ts_ok = |raw: Option<&str>| {
        raw.and_then(rfc3339_ms)
            .and_then(|created| u64::try_from(created).ok())
            .is_some_and(|created| created >= not_before)
    };
    match value["type"].as_str() {
        // Agy native transcript
        Some("USER_INPUT") => {
            ts_ok(value["created_at"].as_str()) && value["content"].as_str().is_some_and(has_marker)
        }
        // Codex rollout `event_msg` (`user_message`)
        Some("event_msg") if value["payload"]["type"] == "user_message" => {
            ts_ok(
                value["timestamp"]
                    .as_str()
                    .or_else(|| value["created_at"].as_str()),
            ) && value["payload"]["message"]
                .as_str()
                .or_else(|| value["payload"]["text"].as_str())
                .is_some_and(has_marker)
        }
        // Codex rollout `response_item` (`role == "user"`)
        Some("response_item") if value["payload"]["role"] == "user" => {
            ts_ok(
                value["timestamp"]
                    .as_str()
                    .or_else(|| value["created_at"].as_str()),
            ) && value_text_has_marker(&value["payload"]["content"], &has_marker)
        }
        // Gemini chat/stream user message
        Some("user") => {
            ts_ok(
                value["timestamp"]
                    .as_str()
                    .or_else(|| value["created_at"].as_str()),
            ) && value_text_has_marker(&value["content"], &has_marker)
        }
        Some("message") if value["role"] == "user" => {
            ts_ok(
                value["timestamp"]
                    .as_str()
                    .or_else(|| value["created_at"].as_str()),
            ) && value_text_has_marker(&value["content"], &has_marker)
        }
        _ => false,
    }
}

fn value_text_has_marker(val: &serde_json::Value, has_marker: &dyn Fn(&str) -> bool) -> bool {
    if let Some(s) = val.as_str() {
        return has_marker(s);
    }
    val.as_array().is_some_and(|items| {
        items.iter().any(|item| {
            item.as_str().is_some_and(has_marker)
                || item["text"].as_str().is_some_and(has_marker)
                || item["content"].as_str().is_some_and(has_marker)
        })
    })
}

impl Follow {
    pub(super) fn recorded_binding(&mut self) {
        if self.binding == Binding::Unbound {
            self.binding = Binding::Bound(None);
        }
    }

    pub(super) fn reading(&mut self, native: &str) {
        if self.cursor.native != native {
            self.cursor = LineCursor {
                native: native.to_string(),
                ..LineCursor::default()
            };
        }
    }

    pub(super) fn kept(&self) -> usize {
        if self.tail.is_empty() {
            usize::from(self.offset > 0)
        } else {
            self.tail.len()
        }
    }

    pub(super) fn advance(&mut self, bytes: &[u8]) {
        self.offset += u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if bytes.len() >= FOLLOW_OVERLAP {
            self.tail = bytes[bytes.len() - FOLLOW_OVERLAP..].to_vec();
        } else {
            self.tail.extend_from_slice(bytes);
            let over = self.tail.len().saturating_sub(FOLLOW_OVERLAP);
            self.tail.drain(..over);
        }
    }
}

#[derive(Clone)]
pub(super) struct Killing {
    pub(super) done: Arc<(std::sync::Mutex<Option<Killed>>, std::sync::Condvar)>,
}

pub(super) type Killed = (Result<(), TerminalError>, std::time::Duration);

impl std::fmt::Debug for Killing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Killing")
    }
}

pub(super) const KILL_IN_LINE: std::time::Duration = std::time::Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Watching {
    /// Files are watched by `FileWatch`; `dirty` marks unread changes (starts
    Watched { dirty: bool },
    /// Watch registration failed: files are read on every pass, and `said`
    Polling { dirty: bool, said: bool },
}

impl Watching {
    pub(super) const fn is_polling(self) -> bool {
        matches!(self, Self::Polling { .. })
    }

    pub(super) const fn is_dirty(self) -> bool {
        match self {
            Self::Watched { dirty } | Self::Polling { dirty, .. } => dirty,
        }
    }

    pub(super) fn mark_dirty(&mut self) {
        match self {
            Self::Watched { dirty } | Self::Polling { dirty, .. } => *dirty = true,
        }
    }

    pub(super) fn clear_dirty(&mut self) {
        match self {
            Self::Watched { dirty } | Self::Polling { dirty, .. } => *dirty = false,
        }
    }

    pub(super) fn fallback_to_poll(&mut self) -> bool {
        let already_said = matches!(*self, Self::Polling { said: true, .. });
        *self = Self::Polling {
            dirty: true,
            said: true,
        };
        !already_said
    }
}

impl Default for Watching {
    fn default() -> Self {
        Self::Watched { dirty: true }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_since_matches_agy_codex_and_gemini_user_lines() {
        let target_cmd = CommandId(42);
        let marker = crate::message::marker(target_cmd);
        let ours = |id: &CommandId| *id == target_cmd;
        let ts = "2026-12-22T12:00:00Z";
        let not_before = u64::try_from(rfc3339_ms(ts).unwrap()).unwrap();

        let agy = format!(r#"{{"type":"USER_INPUT","created_at":"{ts}","content":"hi {marker}"}}"#);
        let codex_ev = format!(
            r#"{{"timestamp":"{ts}","type":"event_msg","payload":{{"type":"user_message","message":"run {marker}"}}}}"#
        );
        let codex_resp = format!(
            r#"{{"timestamp":"{ts}","type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"prompt {marker}"}}]}}}}"#
        );
        let gemini_chat =
            format!(r#"{{"type":"user","timestamp":"{ts}","content":"ask {marker}"}}"#);
        let gemini_stream = format!(
            r#"{{"type":"message","role":"user","timestamp":"{ts}","content":"msg {marker}"}}"#
        );
        let stale = format!(
            r#"{{"timestamp":"2020-01-01T00:00:00Z","type":"event_msg","payload":{{"type":"user_message","message":"{marker}"}}}}"#
        );

        for sample in [agy, codex_ev, codex_resp, gemini_chat, gemini_stream] {
            assert!(
                typed_since(sample.as_bytes(), not_before, &ours),
                "missed: {sample}"
            );
        }
        assert!(!typed_since(stale.as_bytes(), not_before, &ours));
    }
}
