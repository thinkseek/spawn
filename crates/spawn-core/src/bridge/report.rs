//! What one tick did ([`TickReport`]) and the failure keys it records.

use crate::id::CommandId;
use crate::port::WorkspaceError;

/// Result of one tick.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TickReport {
    /// Commands handled.
    pub commands: usize,
    /// Command ids claimed in this pass, in claim order.
    pub command_ids: Vec<CommandId>,
    /// Non-fatal problems, for example a failed commit.
    pub warnings: Vec<String>,
    /// What the Bridge measured and says for the log, not a problem: how
    pub notes: Vec<String>,
}

/// What a failing commit is logged by (objective 205): its kind
pub fn failure_key(error: &WorkspaceError) -> String {
    let (kind, message) = match error {
        WorkspaceError::Refused { code, message } => (format!("refused {code}"), message),
        WorkspaceError::Unavailable(text) => ("unavailable".to_string(), text),
    };
    let first = message.lines().next().unwrap_or_default();
    let mut masked = String::with_capacity(first.len());
    let mut run = String::new();
    let flush = |run: &mut String, masked: &mut String| {
        if run.len() >= 7 {
            masked.push_str("<id>");
        } else {
            masked.push_str(run);
        }
        run.clear();
    };
    for character in first.chars() {
        if character.is_ascii_hexdigit() {
            run.push(character);
        } else {
            flush(&mut run, &mut masked);
            masked.push(character);
        }
    }
    flush(&mut run, &mut masked);
    format!("{kind}: {masked}")
}
