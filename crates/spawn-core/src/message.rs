//! A message into an agent, tracked by its id (docs/fleet-architecture.md
//! §3.4, "Messages").
//!
//! What Spawn types into an engine for a command (an input, a start or a
//! resume with a prompt) is a message, and its id is the command's. The text
//! the Bridge types ends with the command's marker, `[spawn message #<id>]`,
//! on a line of its own after the text (the workspace notices before the
//! text are part of the same message). A text of one line carries it at the
//! end of that line instead, after a space, whatever the pane reads: a
//! program that reads keys raw takes each pasted line break as Enter (unless
//! it asked for a bracketed paste), and one that reads lines submits each
//! pasted line; either would take a marker on a line of its own as a prompt
//! of its own, and act on the text before the Bridge's Enter. After the
//! marker comes one line that says how to answer the message
//! ([`answer_line`], objective 046); for a text of one line it follows the
//! marker after a space, on the same line. The engine's transcript keeps
//! what it
//! was given, so the transcript's user line that holds the marker is the
//! message taken (`message.taken`, crate::ingest), whatever its text: two
//! messages with the same text are told apart by their ids, never by the
//! text or the order.

use crate::id::CommandId;

/// What opens a marker.
const OPEN: &str = "[spawn message #";

/// The marker of `command`: `[spawn message #<id>]`.
pub fn marker(command: CommandId) -> String {
    format!("{OPEN}{}]", command.0)
}

/// How the agent answers the message `command` (objective 046): one line
/// after the marker. `spawn ack` records the answer from the agent's own
/// pane; a task's delivery is answered by the task's report instead.
pub fn answer_line(command: CommandId) -> String {
    let id = command.0;
    format!(
        "(Answer this message by its id: `spawn ack {id} done`, or `spawn ack {id} declined \
         <why>`; if it delivers a task, your report answers it.)"
    )
}

/// `text` as the Bridge types it for `command`: the text, then its marker on
/// a line of its own, then the line that says how to answer it
/// ([`answer_line`]); after a space each, on the text's own line, when
/// `one_line` (the Bridge passes it for every text of one line) and the text
/// is one line.
pub fn marked(text: &str, command: CommandId, one_line: bool) -> String {
    if one_line && !text.contains('\n') {
        format!("{text} {} {}", marker(command), answer_line(command))
    } else {
        format!("{text}\n\n{}\n{}", marker(command), answer_line(command))
    }
}

/// The commands whose markers `text` holds, in the order they appear, each
/// once.
pub fn markers(text: &str) -> Vec<CommandId> {
    let mut found = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(OPEN) {
        rest = &rest[at + OPEN.len()..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0
            && rest[digits..].starts_with(']')
            && let Ok(id) = rest[..digits].parse::<u64>()
        {
            let id = CommandId(id);
            if !found.contains(&id) {
                found.push(id);
            }
        }
    }
    found
}
