//! What engines write, turned into [`EventKind`](crate::event::EventKind)s.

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

pub use agy::agy_line;
pub(crate) use claude::claude_version;
pub use claude::{claude_line, claude_usage};
pub use normalized::{MAX_OUTPUT_PREVIEW_CHARS, Normalized};
pub(crate) use normalized::{output_preview_of, output_preview_str};
pub use summary::{TOOL_SUMMARY_CHARS, tool_summary};
pub use utc::utc_ms;
