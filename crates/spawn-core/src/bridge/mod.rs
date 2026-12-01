//! Agent Bridge: turns commands into executions and persists what happens.
//!
//! The Bridge owns four jobs: start and resume engines, record events, commit
//! workspace state, and map native identifiers to Spawn sessions. It does not
//! run the agent loop and does not judge state.
//!
//! The Bridge is the only writer of a Bridge-sourced `execution.ended`, and
//! it writes that event only after the final checkpoint, the terminal kill
//! and the unmount. A refold of the log therefore never repeats cleanup.
//!
//! **An end's cause and its signal.** The Bridge tells three ends apart:
//! `exited` (the runner wrote the engine's exit status), `stopped` (a Stop
//! or a Discard, a workspace the store kept off its branch) and `lost` (no
//! runner of the Bridge's own runs the execution any more: its terminal is
//! gone, or is there and hosts no runner, which the end's `evidence` says).
//! An engine the OS killed has no exit status, so the runner writes the
//! signal that killed it beside the status (<[`signal_file`](files::signal_file)> of
//! [`exit_file`](files::exit_file), `9` for a SIGKILL) and the end records it: without it a
//! SIGKILL read as a clean exit with no code, and a crash was
//! indistinguishable from an exit. What the Bridge records is the *how*; the
//! *why* — the class a recovery acts on (`crashed`, `disk_full`,
//! `model_unavailable`, `host_restart`, …) — is read from these facts, the
//! transcript's API error lines and the host's own observations by the
//! recovery (`spawn-cli`'s `recover`, docs/fleet-architecture.md §3.1).
//! A turn the model failed ends no execution: Claude Code writes its API
//! error line to the transcript and waits at its prompt, so `turn.failed`
//! keeps the engine's own `apiErrorStatus` and `error` tag for that rule.
//!
//! An input to a busy session waits for its turn (docs/design.md §5). An
//! `Input` from a person or the supervisor (any principal but the loops in
//! [`LOOP_PRINCIPALS`]) that finds the pane not ready, or a capture that
//! keeps failing on a live terminal, records `command.step` `waiting` once
//! (key `<command>:waiting`) and stays unfinished. It is typed on a Ready
//! reading, and a Ready reading is spent by the typing: the next input needs
//! one taken after the previous `typed` (or that typing's turn to have
//! ended). The session's waiting inputs go oldest first: none is typed
//! before an earlier one still waiting. At most once holds as for any
//! input: `typed` succeeds, `typing` without `typed` fails with
//! [`MAY_HAVE_TYPED`]. The loops' own inputs keep their contract: refused at
//! once while the pane is not ready (they retry on their own), and refused
//! behind a waiting input too. A waiting input holds nothing else: the
//! queue hands out what comes behind it (a stop, a discard, a resume, a
//! later input to be recorded waiting). When the execution ends, its
//! waiting inputs fail in the same tick or the next: as stopped if a stop or
//! a discard ended it, otherwise with the end's cause; a resume does not
//! revive them. An input to a session with no execution still fails at
//! once.
//!
//! The wait has no timeout of its own. Its lease approach: a waiting input
//! keeps no lease between ticks. The Bridge holds the claim for the rest of
//! the tick (so a command behind it can be claimed), then releases it
//! ([`CommandQueue::release`](crate::port::CommandQueue::release)) to be claimable again after
//! [`BridgeConfig::input_wait_retry`]; the waiting itself is read from the
//! log, so another or a restarted Bridge carries on where this one stopped.
//! The `waiting` record is not activity: the stall layer and the
//! dispatcher's staleness ignore it, and the Observer covers it like any
//! command step.
//!
//! What a pass reads of a running engine, and when (docs/design.md §5, §6).
//! A pass costs nothing per idle agent. The Bridge watches each live
//! execution's transcript and its runner's exit status ([`FileWatch`](crate::port::FileWatch)) and
//! reads one only when it changed; where no watch can be set for an
//! execution (an error, a filesystem without watches, the platform's
//! limit) its files are read on every pass, as before, and the fallback is
//! said once. The offset rule of [`Bridge::follow_output`] stays: a line
//! written while a read is in progress is read at the next change or pass,
//! never lost.
//!
//! A pane is captured on a pass only when it can matter: a command is in
//! flight on the session (claimed and unfinished), or its transcript has
//! held still for [`BridgeConfig::screen_quiet`] since it last grew and its
//! screen was not read since — with readings repeated on the following
//! passes until two in a row agree, the confirmation a fact needs — or once
//! per [`BridgeConfig::screen_refresh`] as a backstop for a screen that
//! changes with nothing in the transcript (a dialog, a crash to a shell).
//! A turn that ends in the transcript is read on the following passes until
//! a reading accepts input or `screen_refresh` has passed since the turn
//! ended: the engine paints its prompt a moment after the line that ends
//! the turn, and that reading — the worker idle at its prompt — is the one
//! a delivery waits for, so it is never left to the backstop. A busy screen
//! is still recorded again every `screen_refresh` while a turn keeps it
//! busy. An idle session with a quiet transcript and nothing
//! in flight costs no capture between backstops, and no tmux call of its
//! own: whether the fleet still runs is one call per pass
//! ([`TerminalHost::runners`](crate::port::TerminalHost::runners)), so a terminal killed from outside ends its
//! execution as lost on the next pass, as before.
//!
//! Causality (§14): a screen state is recorded from a capture, and a turn's
//! end from the transcript's line. The absence of a capture, or of a
//! transcript change, is never read as a state; a quiet transcript only
//! says when to look at the screen again. So a screen change that decides a
//! delivery (the worker at its prompt, its turn stopped) is recorded no
//! later than a reading of the pane would show it: the prompt a turn's end
//! is followed by is read on the pass it appears, not at the next backstop.

mod abandoned;
mod active;
mod advancing;
mod archive;
mod archive_end;
mod archive_state;
mod checkpoints;
mod claude;
mod config;
mod construct;
mod deny;
mod ending;
mod files;
mod folding;
mod follow;
mod handling;
mod input;
mod input_rules;
mod killing;
mod launching;
mod mounting;
mod mounts;
mod native;
mod output;
mod pane;
mod prefetch;
mod pressing;
mod prompt_state;
mod prompting;
mod recovery;
mod report;
mod screens;
mod session;
mod session_setup;
mod stamps;
mod starting;
mod state;
mod steps;
mod steps_state;
mod stop;
mod tick;
mod trust;
mod view;

#[cfg(test)]
mod tests;

pub use crate::port::{BridgeShard, ShardCoverage, ShardCoveragePolicy, ShardPartition};
pub use archive_state::{ARCHIVE_GONE, ARCHIVE_SLACK_MS, PROGRESS_REFRESH_MS};
pub use claude::{
    CLAUDE_DIR_SENSITIVE, CROSS_SESSION_INBOUND, MODEL_SLOTS, claude_arguments, claude_dir_deny,
    claude_dir_rules, claude_session_id, claude_settings, claude_settings_for_model,
    claude_settings_in,
};
pub use config::{
    BACKSTOPS_PER_PASS, BridgeConfig, CCR_HEALTH_LIMIT, CCR_NOT_READY, END_ATTEMPTS, END_RETRY_MS,
    ENGINE_UNAVAILABLE, EngineViewPolicy, LaunchEnvironment, ModelRelay, ccr_health_answer,
};
pub use deny::CREDENTIAL_DENY;
pub use files::transcript_path;
pub use input_rules::{
    GONE_DIALOG, LOOP_PRINCIPALS, MAY_HAVE_TYPED, PANE_NOT_READY, RESOLVE_PRINCIPAL, TRUST_OFF,
    trust_answer_key, waits,
};
pub use report::{TickReport, failure_key};
pub use state::Bridge;
