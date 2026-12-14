//! Who waits for a ready pane and who is refused at once

use super::active::Active;
use crate::event::{EndCause, EventRecord};
use crate::id::ExecutionId;
use crate::port::TerminalError;
use crate::screen::ScreenState;

/// How an input fails when the pane does not show a prompt that takes
pub const PANE_NOT_READY: &str = "does not accept input";

/// Principals of Spawn's own loops. Their inputs are refused at once when
pub const LOOP_PRINCIPALS: [&str; 4] = [
    "spawn-dispatch",
    "spawn-integrate",
    "spawn-liveness",
    RESOLVE_PRINCIPAL,
];

/// The principal of the automatic answers to an engine's dialogs: the
pub const RESOLVE_PRINCIPAL: &str = "spawn-resolve";

/// Why a start's wait for its prompt did not end under
pub const TRUST_OFF: &str = "the engine shows its startup trust dialog and SPAWN_AUTO_APPROVE=off: \
     nothing answers it automatically. A key from the agent page or /api/approvals waits behind \
     this start and cannot reach the dialog: answer it in the engine's terminal itself, or set \
     SPAWN_AUTO_APPROVE=startup and resume the session";

/// How a resolver's key ends when the dialog it answered is gone, or a
pub const GONE_DIALOG: &str = "the dialog this answer was for is gone: nothing pressed";

/// The idempotency key of the `n`-th key (from 1) of the Bridge's answer
pub fn trust_answer_key(execution: &ExecutionId, n: usize) -> String {
    format!("resolve:{execution}:trust:1:{n}")
}

/// Whether an input from `principal` waits for its turn instead of being
pub fn waits(principal: &str) -> bool {
    !LOOP_PRINCIPALS.contains(&principal)
}

pub(super) fn fold_screen(active: &mut Active, state: ScreenState, record: &EventRecord) {
    if active.follow.screen.map(|(known, _)| known) != Some(state) {
        active.follow.screen = Some((state, record.recorded_at.0));
    }
    if let Some(seq) = record
        .event
        .source_event_id
        .as_deref()
        .and_then(|key| keyed_screen_seq(key, &active.execution_id))
    {
        active.follow.keyed_seq = Some(seq);
    }
}

fn keyed_screen_seq(key: &str, execution: &ExecutionId) -> Option<u64> {
    let rest = key.strip_prefix(execution.as_str())?.strip_prefix(":hs:")?;
    let (_, seq) = rest.rsplit_once(':')?;
    seq.parse().ok()
}

pub(super) fn cause_name(cause: EndCause) -> &'static str {
    match cause {
        EndCause::Exited => "exited",
        EndCause::Stopped => "stopped",
        EndCause::Lost => "lost",
    }
}

pub(super) fn untyped_because(cause: Option<EndCause>) -> String {
    match cause {
        Some(EndCause::Stopped) => "the session was stopped before the input was typed".to_string(),
        Some(EndCause::Exited) => {
            "the session's execution ended (exited) before the input was typed".to_string()
        }
        Some(EndCause::Lost) => {
            "the session's execution ended (lost) before the input was typed".to_string()
        }
        None => "the session's execution ended before the input was typed".to_string(),
    }
}

pub(super) enum Untyped {
    /// Refused before any key went (the text could not be staged): nothing
    Refused(TerminalError),
    /// Failed once the keys began to go (`command.typing` is recorded).
    Unknown(TerminalError),
}

/// How a command that may or may not have typed its text fails (the log
pub const MAY_HAVE_TYPED: &str =
    "may have been typed and the log cannot tell; it is not typed again";

pub(super) fn files_digest(files: &[String]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for file in files {
        for byte in file.bytes().chain(std::iter::once(0)) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}
