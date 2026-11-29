//! Who waits for a ready pane and who is refused at once
//! ([`LOOP_PRINCIPALS`], [`waits`]), and how an untyped input fails.

use super::active::Active;
use crate::event::{EndCause, EventRecord};
use crate::id::ExecutionId;
use crate::port::TerminalError;
use crate::screen::ScreenState;

/// How an input fails when the pane does not show a prompt that takes
/// text (`pane state <state> does not accept input`), or when the terminal,
/// still there, kept failing the capture or the staging of the text:
/// refused before anything was typed, so nothing reached the engine. The pane may be a
/// moment from ready: a turn's end reaches the transcript before the screen
/// settles at the prompt.
pub const PANE_NOT_READY: &str = "does not accept input";

/// Principals of Spawn's own loops. Their inputs are refused at once when
/// the pane cannot take them ([`PANE_NOT_READY`]) and retried on their own
/// schedule (the dispatcher's delivery retries, which its stall evidence
/// reads); every other principal's input (a person's, the supervisor's)
/// waits for its turn ([`CommandStep::Waiting`](crate::event::CommandStep::Waiting)). The resolver
/// ([`RESOLVE_PRINCIPAL`]) submits only `key` commands, which never wait in
/// any case: listing it changes no input rule.
pub const LOOP_PRINCIPALS: [&str; 4] = [
    "spawn-dispatch",
    "spawn-integrate",
    "spawn-liveness",
    RESOLVE_PRINCIPAL,
];

/// The principal of the automatic answers to an engine's dialogs: the
/// run-time resolver of `spawn loop` (`spawn-cli`'s `resolve.rs`) and the
/// Bridge's own answer to a startup trust dialog, each a `key` command on
/// the record (design section 6.3, "What the audit shows").
pub const RESOLVE_PRINCIPAL: &str = "spawn-resolve";

/// Why a start's wait for its prompt did not end under
/// `SPAWN_AUTO_APPROVE=off` ([`BridgeConfig::auto_trust`](super::config::BridgeConfig::auto_trust)).
pub const TRUST_OFF: &str = "the engine shows its startup trust dialog and SPAWN_AUTO_APPROVE=off: \
     nothing answers it automatically. A key from the agent page or /api/approvals waits behind \
     this start and cannot reach the dialog: answer it in the engine's terminal itself, or set \
     SPAWN_AUTO_APPROVE=startup and resume the session";

/// How a resolver's key ends when the dialog it answered is gone, or a
/// person (or another command) acted on the pane since it was submitted:
/// nothing pressed, no `pressing` recorded ([`Bridge::press`](super::state::Bridge::press)).
pub const GONE_DIALOG: &str = "the dialog this answer was for is gone: nothing pressed";

/// The idempotency key of the `n`-th key (from 1) of the Bridge's answer
/// to the startup trust dialog of `execution`: `resolve:<execution>:trust:1:<n>`,
/// the resolver's key shape with the dialog named `trust`. A restarted
/// Bridge that sees the dialog again submits the same keys, finds them
/// pressed, and presses nothing twice.
pub fn trust_answer_key(execution: &ExecutionId, n: usize) -> String {
    format!("resolve:{execution}:trust:1:{n}")
}

/// Whether an input from `principal` waits for its turn instead of being
/// refused while the pane cannot take it.
pub fn waits(principal: &str) -> bool {
    !LOOP_PRINCIPALS.contains(&principal)
}

/// A `screen.observed` of the running execution, read back after a
/// restart: the last recorded screen, and the host reading the newest keyed
/// screen was keyed by (carry list N12). A restarted Bridge never keys that
/// reading again, so a screen recorded unkeyed under it before the restart
/// (a draft over a ready pane, the same `seq`) is followed by one recorded
/// unkeyed after it, not by a keyed one the log refuses as a repeat. The
/// Bridge's own readings keep its own clock, which the refresh is timed by.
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

/// The host reading's `seq` a keyed `screen.observed` of `execution` was
/// recorded under: its key is `<execution>:hs:<server pid>.<server start>:<seq>`
/// ([`Bridge::follow_screen`](super::state::Bridge::follow_screen)).
fn keyed_screen_seq(key: &str, execution: &ExecutionId) -> Option<u64> {
    let rest = key.strip_prefix(execution.as_str())?.strip_prefix(":hs:")?;
    let (_, seq) = rest.rsplit_once(':')?;
    seq.parse().ok()
}

/// The wire name of an end's cause.
pub(super) fn cause_name(cause: EndCause) -> &'static str {
    match cause {
        EndCause::Exited => "exited",
        EndCause::Stopped => "stopped",
        EndCause::Lost => "lost",
    }
}

/// The failure of an input that waited and was never typed, the session's
/// execution having ended first (`cause`, when the log says).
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

/// Why text sent into a terminal did not arrive.
pub(super) enum Untyped {
    /// Refused before any key went (the text could not be staged): nothing
    /// reached the engine and nothing says it might have.
    Refused(TerminalError),
    /// Failed once the keys began to go (`command.typing` is recorded):
    /// some or all of it may have arrived.
    Unknown(TerminalError),
}

/// How a command that may or may not have typed its text fails (the log
/// shows typing began and nothing shows it arrived): it is not typed again,
/// and whoever sent it must not send it again blindly either.
pub const MAY_HAVE_TYPED: &str =
    "may have been typed and the log cannot tell; it is not typed again";

/// A digest of a list of paths that stays the same across builds and hosts
/// (FNV-1a over the paths, each ended by a NUL): part of a record's key.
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
