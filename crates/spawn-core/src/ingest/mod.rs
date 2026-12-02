//! What engines write, turned into [`EventKind`](crate::event::EventKind)s.
//!
//! The Bridge follows the files an engine writes anyway, through the
//! terminal host, so nothing depends on the engine reporting to Spawn:
//!
//! Claude Code's session transcript, one JSON object per line
//! ([`claude_line`]).
//!
//! The Antigravity CLI's (`agy`) full transcript
//! (`brain/<conversation>/.system_generated/logs/transcript_full.jsonl`),
//! one step per line ([`agy_line`]), keyed by the conversation and the
//! step.
//!
//! Lines that carry no Spawn meaning give nothing, so a new engine release
//! adds no failure mode. Events carry a key the engine made unique (the
//! line's `uuid`, the `tool_use_id`, a background job's id with the call
//! that started it or a digest of the notification that ended it), so
//! reading a file again appends nothing twice.

mod agy;
mod agy_end;
mod agy_generic;
mod agy_ids;
mod agy_pending;
mod agy_planner;
mod agy_tracked;
mod claude;
mod command;
mod jobs;
mod normalized;
mod plain;
mod summary;
mod utc;

#[cfg(test)]
mod tests;

pub use agy::agy_line;
pub(crate) use claude::claude_version;
pub use claude::{claude_line, claude_usage};
pub use normalized::{MAX_OUTPUT_PREVIEW_CHARS, Normalized};
pub(crate) use normalized::{output_preview_of, output_preview_str};
pub use summary::{TOOL_SUMMARY_CHARS, tool_summary};
pub use utc::utc_ms;
