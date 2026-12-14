//! Reading a transcript forward ([`Follow`]): the offset rule, the
//! overlap a rebind reads again, the watch, the binding and the kill.

use std::sync::Arc;

use super::archive_state::Archiving;
use super::stamps::rfc3339_ms;
use crate::driver::LineCursor;
use crate::id::CommandId;
use crate::port::TerminalError;
use crate::screen::ScreenState;

/// Whether an execution's native session is known: named by the Bridge, or
/// resumed, or (an engine that names its own, [`SessionBinding::Reported`](crate::driver::SessionBinding::Reported))
/// reported by the host and checked ([`Bridge::bind_reported`](super::state::Bridge::bind_reported)). Until it
/// is, such an engine's transcript is not read: the session's last one is
/// another execution's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum Binding {
    /// Not known yet.
    #[default]
    Unbound,
    /// Known; the native session when this Bridge bound it itself, before
    /// the log's record of it is folded.
    Bound(Option<String>),
}

impl Binding {
    /// Known from the start for a resume (its session is the one resumed).
    pub(super) fn resumed(resume: bool) -> Self {
        if resume {
            Self::Bound(None)
        } else {
            Self::Unbound
        }
    }
}

/// Whether the next Bridge pass should recapture the pane.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum CaptureRetry {
    #[default]
    Idle,
    NextPass,
}

impl CaptureRetry {
    pub(super) const fn from_retry(retry: bool) -> Self {
        if retry { Self::NextPass } else { Self::Idle }
    }
}

/// The Bridge's own view of a running engine, rebuilt after a restart: read
/// positions start at zero (event keys make a second read a no-op), and the
/// last recorded screen is folded from the log.
#[derive(Debug, Clone, Default)]
pub(super) struct Follow {
    /// The watch on its files.
    pub(super) watch: Watching,
    /// When its transcript last grew and its screen has not been read since,
    /// by the Bridge's clock. The pane is due once the transcript has held
    /// still for [`BridgeConfig::screen_quiet`](super::config::BridgeConfig::screen_quiet).
    pub(super) unread_since: Option<i64>,
    /// Its last capture could not be recorded (one reading is not a fact, or
    /// it read [`ScreenState::Unknown`]): capture again next pass.
    pub(super) capture_retry: CaptureRetry,
    /// When a turn of this execution last ended in its transcript, by the
    /// Bridge's clock, while the screen has not yet shown the turn over (a
    /// reading that accepts input). The engine paints the prompt a moment
    /// after the line that ends the turn, and that reading decides a
    /// delivery: the pane is read on the following passes until it is here,
    /// or [`BridgeConfig::screen_refresh`](super::config::BridgeConfig::screen_refresh) has passed since the turn ended.
    pub(super) settling: Option<i64>,
    /// When its pane was last captured.
    pub(super) last_capture: Option<i64>,
    /// When to read its files next although nothing was watched: the grace
    /// after which a transcript that never appeared is reported, or the next
    /// pass after a read that came back full (more waits to be read).
    pub(super) due_at: Option<i64>,
    /// Bytes of the transcript read so far.
    pub(super) offset: u64,
    /// What the engine's driver keeps between transcript lines.
    pub(super) cursor: LineCursor,
    /// The last bytes read before `offset`, at most [`FOLLOW_OVERLAP`]:
    /// what the file must still hold there for the offset to mean anything.
    /// A file that is shorter than the offset, or holds other bytes before
    /// it, shrank or was replaced (a rewrite, a restore, a file renamed over
    /// it), and is read again from the start ([`Bridge::follow_output`](super::state::Bridge::follow_output)).
    /// Empty after a restart: then only the length is checked.
    pub(super) tail: Vec<u8>,
    /// The last screen state recorded, and when.
    pub(super) screen: Option<(ScreenState, i64)>,
    /// A state read once and not recorded yet: a screen is recorded when
    /// two readings in a row agree, so a frame mid-redraw is not a fact.
    pub(super) seen: Option<ScreenState>,
    /// When this Bridge first followed the execution, by its own clock.
    pub(super) first_seen: Option<i64>,
    /// Whether the execution's native session is known ([`Binding`]).
    pub(super) binding: Binding,
    /// When [`Bridge::bind_reported`](super::state::Bridge::bind_reported) last scanned the engine's
    /// conversations for this execution's, by the Bridge's clock: at most
    /// once per [`SCAN_INTERVAL_MS`], since each scan may read up to
    /// [`crate::port::DEFAULT_SESSION_SCAN_LIMIT`] transcripts.
    pub(super) scanned_at: Option<i64>,
    /// The host's agent reading (its `seq`) a recorded screen was last
    /// keyed by: a reading recorded once is never keyed again.
    pub(super) keyed_seq: Option<u64>,
    /// The engine's file is missing after the start grace, or unreadable;
    /// warned once.
    pub(super) warned: bool,
    /// The runner's exit file is unreadable; warned once.
    pub(super) exit_warned: bool,
    /// Final checkpoints of this execution's end that failed. The
    /// workspace stays mounted until one succeeds (or a `discard`); from
    /// [`END_ATTEMPTS`](super::config::END_ATTEMPTS) on the end is stalled.
    pub(super) end_failures: u32,
    /// When the end's final checkpoint was last tried, by the Bridge's
    /// clock: a stalled end retries every [`END_RETRY_MS`](super::config::END_RETRY_MS).
    pub(super) end_tried_at: Option<i64>,
    /// When the end's kill last failed (the runner outlived it), by the
    /// Bridge's clock: a kill waits up to its bound for the runner's
    /// processes (TerminalHost::terminate), so it is tried again only after
    /// [`END_RETRY_MS`](super::config::END_RETRY_MS), discard or not (rev-f on 204d1a1f).
    pub(super) kill_failed_at: Option<i64>,
    /// Why the end's last attempt failed (its kill, or its final
    /// checkpoint), until one gets through. A stop that finds its end not
    /// done says this, whichever pass of the Bridge read the failure: the
    /// ticks go on with the end too, and may read a kill's result before
    /// the stop is claimed again.
    pub(super) end_error: Option<String>,
    /// The end's kill, running off the Bridge's loop while it waits for the
    /// engine's processes to exit ([`TerminalHost::terminate_waits`](crate::port::TerminalHost::terminate_waits)):
    /// each end attempt reads whether it is done; until then the end is
    /// pending, which is no failure.
    pub(super) killing: Option<Killing>,
    /// The workspace answered [`WORKSPACE_STALE`](crate::port::WORKSPACE_STALE) with this message: it
    /// cannot checkpoint to its branch again, and its state is kept off it,
    /// so the execution is ended (and its workspace unmounted) instead of
    /// retried.
    pub(super) stale: Option<String>,
    /// The key ([`failure_key`](super::report::failure_key)) of the commit failure this execution's
    /// checkpoints are in, while one is (objective 205): a failing commit
    /// is retried every pass, but logged only when it starts failing or
    /// fails for another cause, and once more ("commit available again")
    /// when a commit gets through after it. In memory only: a restarted
    /// loop logs a failure that is still there once more.
    pub(super) commit_failed: Option<String>,
    /// The engine's version, once read from this execution's transcript
    /// and recorded.
    pub(super) version: Option<String>,
    /// What the Bridge saw when it found no runner of its own running the
    /// execution (the terminal gone, or there and hosting no runner): the
    /// end record's `evidence`.
    pub(super) evidence: Option<String>,
    /// Where the transcript archive stands with its transcript.
    pub(super) archiving: Archiving,
}

/// How many bytes before its read position the Bridge keeps of a
/// transcript to tell a file that went on from one that shrank or was
/// replaced, as the archive's copier does with its copies
/// (transcripts.rs `OVERLAP`).
const FOLLOW_OVERLAP: usize = 4096;

/// The least time between two scans of an engine's conversations for an
/// execution's own ([`Bridge::bind_reported`](super::state::Bridge::bind_reported)), in milliseconds.
pub(super) const SCAN_INTERVAL_MS: i64 = 2_000;

/// A prompt (`USER_INPUT`) of agy's full transcript `bytes`, written at or
/// after `not_before` (its `created_at`, epoch ms; none or unreadable is
/// not), holds a marker `ours` accepts ([`Bridge::bind_reported`](super::state::Bridge::bind_reported)).
pub(super) fn typed_since(
    bytes: &[u8],
    not_before: u64,
    ours: &dyn Fn(&CommandId) -> bool,
) -> bool {
    String::from_utf8_lossy(bytes).lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line).is_ok_and(|value| {
            value["type"] == "USER_INPUT"
                && value["created_at"]
                    .as_str()
                    .and_then(rfc3339_ms)
                    .and_then(|created| u64::try_from(created).ok())
                    .is_some_and(|created| created >= not_before)
                && value["content"]
                    .as_str()
                    .is_some_and(|content| crate::message::markers(content).iter().any(ours))
        })
    })
}

impl Follow {
    /// The log records the execution's native session: it is known, as
    /// this Bridge bound it or not.
    pub(super) fn recorded_binding(&mut self) {
        if self.binding == Binding::Unbound {
            self.binding = Binding::Bound(None);
        }
    }

    /// The driver reads the lines of `native`: its keys begin with the
    /// session whose lines they are, so another session starts afresh.
    pub(super) fn reading(&mut self, native: &str) {
        if self.cursor.native != native {
            self.cursor = LineCursor {
                native: native.to_string(),
                ..LineCursor::default()
            };
        }
    }

    /// How many bytes before the offset a read checks: the tail kept, or,
    /// with none (after a restart), one, which says the file still reaches
    /// the offset.
    pub(super) fn kept(&self) -> usize {
        if self.tail.is_empty() {
            usize::from(self.offset > 0)
        } else {
            self.tail.len()
        }
    }

    /// `bytes`, read from the transcript at `offset`, are dealt with: the
    /// offset moves past them, and the tail keeps their last bytes.
    pub(super) fn advance(&mut self, bytes: &[u8]) {
        self.offset += u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if bytes.len() >= FOLLOW_OVERLAP {
            self.tail = bytes[bytes.len() - FOLLOW_OVERLAP..].to_vec();
        } else {
            self.tail.extend_from_slice(bytes);
            let over = self.tail.len().saturating_sub(FOLLOW_OVERLAP);
            self.tail.drain(..over);
        }
    }
}

/// A kill of an execution's terminal running on a thread of its own
/// ([`Bridge::kill`](super::state::Bridge::kill)): its result and how long it waited, once it is done.
#[derive(Clone)]
pub(super) struct Killing {
    pub(super) done: Arc<(std::sync::Mutex<Option<Killed>>, std::sync::Condvar)>,
}

/// A kill's result and its wait.
pub(super) type Killed = (Result<(), TerminalError>, std::time::Duration);

impl std::fmt::Debug for Killing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Killing")
    }
}

/// How long an end waits in line for a kill run off the loop before it
/// leaves it running and goes on: a terminal already gone (its processes
/// exited) is done well within it, so its end finishes in the same tick.
pub(super) const KILL_IN_LINE: std::time::Duration = std::time::Duration::from_millis(50);

/// The watch on an execution's files ([`FileWatch`](crate::port::FileWatch)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Watching {
    /// Files are watched by `FileWatch`; `dirty` marks unread changes (starts
    /// `true` so the first pass reads).
    Watched { dirty: bool },
    /// Watch registration failed: files are read on every pass, and `said`
    /// latches the one-time fallback warning.
    Polling { dirty: bool, said: bool },
}

impl Watching {
    pub(super) const fn is_polling(self) -> bool {
        matches!(self, Self::Polling { .. })
    }

    pub(super) const fn is_dirty(self) -> bool {
        match self {
            Self::Watched { dirty } | Self::Polling { dirty, .. } => dirty,
        }
    }

    pub(super) fn mark_dirty(&mut self) {
        match self {
            Self::Watched { dirty } | Self::Polling { dirty, .. } => *dirty = true,
        }
    }

    pub(super) fn clear_dirty(&mut self) {
        match self {
            Self::Watched { dirty } | Self::Polling { dirty, .. } => *dirty = false,
        }
    }

    /// Switch to polling mode and return `true` the first time (so the
    /// fallback warning is emitted once).
    pub(super) fn fallback_to_poll(&mut self) -> bool {
        let already_said = matches!(*self, Self::Polling { said: true, .. });
        *self = Self::Polling {
            dirty: true,
            said: true,
        };
        !already_said
    }
}

impl Default for Watching {
    fn default() -> Self {
        // Nothing has been read yet: the first pass reads.
        Self::Watched { dirty: true }
    }
}
