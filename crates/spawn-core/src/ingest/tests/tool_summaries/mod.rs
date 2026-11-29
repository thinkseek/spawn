#![cfg(test)]
//! A tool call's summary: what each tool keeps, and what never reaches it.

use crate::ingest::tool_summary;

mod credentials;
mod lines;
mod words;

fn summary(tool: &str, input: &serde_json::Value) -> Option<String> {
    tool_summary(tool, Some(input))
}
