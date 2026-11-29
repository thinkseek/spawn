#![cfg(test)]
//! The ingest readers on lines as the engines write them.

use super::claude_line;

mod agy;
mod claude;
mod jobs;
mod tool_summaries;
mod usage;
mod utc;

fn kinds(line: &str) -> Vec<(String, Option<String>)> {
    claude_line(line)
        .into_iter()
        .map(|event| (event.kind.name().to_string(), event.source_event_id))
        .collect()
}
