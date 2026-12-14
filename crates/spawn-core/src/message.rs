//! A message into an agent, tracked by its id (docs/fleet-architecture.md

use crate::id::CommandId;

const OPEN: &str = "[spawn message #";

/// The marker of `command`: `[spawn message #<id>]`.
pub fn marker(command: CommandId) -> String {
    format!("{OPEN}{}]", command.0)
}

/// How the agent answers the message `command` (objective 046): one line
pub fn answer_line(command: CommandId) -> String {
    let id = command.0;
    format!(
        "(Answer this message by its id: `spawn ack {id} done`, or `spawn ack {id} declined \
         <why>`; if it delivers a task, your report answers it.)"
    )
}

/// `text` as the Bridge types it for `command`: the text, then its marker on
pub fn marked(text: &str, command: CommandId, one_line: bool) -> String {
    if one_line && !text.contains('\n') {
        format!("{text} {} {}", marker(command), answer_line(command))
    } else {
        format!("{text}\n\n{}\n{}", marker(command), answer_line(command))
    }
}

/// The commands whose markers `text` holds, in the order they appear, each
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
