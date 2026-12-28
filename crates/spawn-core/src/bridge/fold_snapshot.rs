//! Per-session cold-start fold snapshots (issue `thinkseek/spawn#379` Goal 3,

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::driver::{LineCursor, PendingCancel, driver_or_default};
use crate::event::{CheckpointReason, EndCause, GlobalPosition, ModelProfile};
use crate::id::{AgentId, CommandId, CommitId, ExecutionId, SessionId, WorkspaceId};
use crate::node_proto::codec::sha256_hex;
use crate::port::{FoldSnapshotRow, SessionFoldSnapshotStore, StoreError};
use crate::screen::ScreenState;

use super::active::Active;
use super::follow::{Binding, Follow};
use super::state::Bridge;
use super::steps_state::{Inputs, Press, Steps, TypingStep};
use super::view::SessionView;

/// The snapshot format version. Bump when the [`SessionFoldState`] encoding
pub const FOLD_SNAPSHOT_VERSION: u32 = 1;

const HEADER_PREFIX: &str = "spawn-session-fold-snapshot ";

/// Default interval between periodic snapshot flushes in a long-lived loop.
pub const DEFAULT_FLUSH_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq, Error)]
enum FoldSnapshotError {
    #[error("not a spawn-session-fold-snapshot blob")]
    BadHeader,
    #[error("snapshot version {found} is not supported (this build {expected})")]
    Version { found: u32, expected: u32 },
    #[error("snapshot of session {actual:?} loaded for {expected:?}")]
    WrongSession { expected: String, actual: String },
    #[error("snapshot damaged: its body does not match its digest")]
    DigestMismatch,
    #[error("snapshot body refused: {0}")]
    Body(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionFoldState {
    agent_id: AgentId,
    unfinished: Vec<u64>,
    native: Option<String>,
    seen_claude_events: Vec<String>,
    natives: Vec<String>,
    transcript_read: bool,
    model: ModelProfile,
    engine: String,
    model_label: Option<String>,
    active: Option<ActiveFoldState>,
    recorded_head: Option<(String, u64)>,
    latest: Option<(String, u64, bool)>,
    steps: Vec<(u64, StepsFoldState)>,
    last_message: Option<(String, u64)>,
    inputs: InputsFoldState,
    accepted_at: Vec<(u64, u64)>,
    last_effect: Option<u64>,
    last_progress_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ActiveFoldState {
    execution_id: String,
    workspace: String,
    checkpoint: Option<CheckpointReason>,
    reported_end: Option<(EndCause, Option<i32>, Option<i32>)>,
    unmounting: bool,
    started_at: u64,
    binding: BindingFold,
    screen: Option<(ScreenState, i64)>,
    keyed_seq: Option<u64>,
    end_failures: u32,
    /// The transcript read position the execution started at
    offset: u64,
    #[serde(default)]
    tail: Vec<u8>,
    #[serde(default)]
    cursor: LineCursorFold,
    #[serde(default)]
    preexisting_natives: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct LineCursorFold {
    #[serde(default)]
    lines: u64,
    #[serde(default)]
    native: String,
    #[serde(default)]
    pending_tools: Vec<(u64, usize)>,
    #[serde(default)]
    pending_cancels: Vec<((u64, usize), PendingCancel)>,
    #[serde(default)]
    open_jobs: BTreeSet<String>,
    #[serde(default)]
    open_subagents: BTreeSet<String>,
    #[serde(default)]
    closed_jobs: BTreeSet<String>,
    #[serde(default)]
    last_step: Option<u64>,
}

impl LineCursorFold {
    fn from_cursor(cursor: &LineCursor) -> Self {
        Self {
            lines: cursor.lines,
            native: cursor.native.clone(),
            pending_tools: cursor.pending_tools.clone(),
            pending_cancels: cursor
                .pending_cancels
                .iter()
                .map(|(at, cancel)| (*at, cancel.clone()))
                .collect(),
            open_jobs: cursor.open_jobs.clone(),
            open_subagents: cursor.open_subagents.clone(),
            closed_jobs: cursor.closed_jobs.clone(),
            last_step: cursor.last_step,
        }
    }

    fn into_cursor(self) -> LineCursor {
        LineCursor {
            lines: self.lines,
            native: self.native,
            pending_tools: self.pending_tools,
            pending_cancels: self.pending_cancels.into_iter().collect(),
            open_jobs: self.open_jobs,
            open_subagents: self.open_subagents,
            closed_jobs: self.closed_jobs,
            last_step: self.last_step,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum BindingFold {
    Unbound {},
    Bound { native: Option<String> },
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct TypingFold {
    typing_at: Option<u64>,
    typed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct StepsFoldState {
    mounted: Option<String>,
    mounts: u32,
    released: bool,
    started: bool,
    #[serde(flatten)]
    typing: TypingFold,
    press: Press,
}

impl StepsFoldState {
    fn from_steps(steps: &Steps) -> Self {
        Self {
            mounted: steps.mounted.as_ref().map(|w| w.as_str().to_owned()),
            mounts: steps.mounts,
            released: steps.released,
            started: steps.started,
            typing: TypingFold {
                typing_at: steps.typing.typing_at().map(|p| p.0),
                typed: steps.typing.is_typed(),
            },
            press: steps.press,
        }
    }

    fn into_steps(self) -> Result<Steps, FoldSnapshotError> {
        Ok(Steps {
            mounted: self.mounted.as_deref().map(parse_workspace).transpose()?,
            mounts: self.mounts,
            released: self.released,
            started: self.started,
            typing: TypingStep::from_parts(
                self.typing.typing_at.map(GlobalPosition),
                self.typing.typed,
            ),
            press: self.press,
        })
    }
}

fn parse_execution(raw: &str) -> Result<ExecutionId, FoldSnapshotError> {
    ExecutionId::new(raw).map_err(|e| FoldSnapshotError::Body(e.to_string()))
}

fn parse_workspace(raw: &str) -> Result<WorkspaceId, FoldSnapshotError> {
    WorkspaceId::new(raw).map_err(|e| FoldSnapshotError::Body(e.to_string()))
}

fn parse_exec_pos(raw: &str, pos: u64) -> Result<(ExecutionId, GlobalPosition), FoldSnapshotError> {
    Ok((parse_execution(raw)?, GlobalPosition(pos)))
}

fn sorted_cmd_exec<'a>(
    entries: impl IntoIterator<Item = (&'a CommandId, &'a Option<ExecutionId>)>,
) -> Vec<(u64, Option<String>)> {
    let mut out: Vec<_> = entries
        .into_iter()
        .map(|(c, e)| (c.0, e.as_ref().map(|x| x.as_str().to_owned())))
        .collect();
    out.sort_by_key(|(c, _)| *c);
    out
}

fn parse_cmd_exec<C: FromIterator<(CommandId, Option<ExecutionId>)>>(
    entries: Vec<(u64, Option<String>)>,
) -> Result<C, FoldSnapshotError> {
    entries
        .into_iter()
        .map(|(c, e)| Ok((CommandId(c), e.as_deref().map(parse_execution).transpose()?)))
        .collect()
}

fn exec_pos_out(pair: Option<&(ExecutionId, GlobalPosition)>) -> Option<(String, u64)> {
    pair.map(|(e, p)| (e.as_str().to_owned(), p.0))
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct InputsFoldState {
    waiting: Vec<(u64, Option<String>)>,
    ended: Vec<(String, EndCause)>,
    typed: Option<(String, u64, u64)>,
    ready: Option<(String, u64)>,
    turn_end: Option<(String, u64)>,
    command_completed: Vec<(u64, Option<String>)>,
}

impl InputsFoldState {
    fn from_inputs(inputs: &Inputs) -> Self {
        let mut ended: Vec<_> = inputs
            .ended
            .iter()
            .map(|(e, cause)| (e.as_str().to_owned(), *cause))
            .collect();
        ended.sort_by(|a, b| a.0.cmp(&b.0));
        Self {
            waiting: sorted_cmd_exec(&inputs.waiting),
            ended,
            typed: inputs
                .typed
                .as_ref()
                .map(|(e, p, c)| (e.as_str().to_owned(), p.0, c.0)),
            ready: exec_pos_out(inputs.ready.as_ref()),
            turn_end: exec_pos_out(inputs.turn_end.as_ref()),
            command_completed: sorted_cmd_exec(&inputs.command_completed),
        }
    }

    fn into_inputs(self) -> Result<Inputs, FoldSnapshotError> {
        Ok(Inputs {
            waiting: parse_cmd_exec(self.waiting)?,
            ended: self
                .ended
                .into_iter()
                .map(|(e, cause)| Ok((parse_execution(&e)?, cause)))
                .collect::<Result<HashMap<_, _>, _>>()?,
            typed: self
                .typed
                .map(|(e, p, c)| Ok((parse_execution(&e)?, GlobalPosition(p), CommandId(c))))
                .transpose()?,
            ready: self.ready.map(|(e, p)| parse_exec_pos(&e, p)).transpose()?,
            turn_end: self
                .turn_end
                .map(|(e, p)| parse_exec_pos(&e, p))
                .transpose()?,
            command_completed: parse_cmd_exec(self.command_completed)?,
        })
    }
}

impl SessionFoldState {
    fn from_view(view: &SessionView) -> Self {
        let mut unfinished: Vec<u64> = view.unfinished.iter().map(|c| c.0).collect();
        unfinished.sort_unstable();
        let mut seen_claude_events: Vec<String> = view.seen_claude_events.iter().cloned().collect();
        seen_claude_events.sort();
        let mut natives: Vec<String> = view.natives.iter().cloned().collect();
        natives.sort();
        let mut steps: Vec<(u64, StepsFoldState)> = view
            .steps
            .iter()
            .map(|(c, s)| (c.0, StepsFoldState::from_steps(s)))
            .collect();
        steps.sort_by_key(|(c, _)| *c);
        let mut accepted_at: Vec<(u64, u64)> =
            view.accepted_at.iter().map(|(c, p)| (c.0, p.0)).collect();
        accepted_at.sort_unstable();
        Self {
            agent_id: view.agent_id.clone(),
            unfinished,
            native: view.native.clone(),
            seen_claude_events,
            natives,
            transcript_read: view.transcript_read,
            model: view.model,
            engine: view.engine.clone(),
            model_label: view.model_label.clone(),
            active: view.active.as_ref().map(ActiveFoldState::from_active),
            recorded_head: view
                .recorded_head
                .as_ref()
                .map(|(c, p)| (c.as_str().to_owned(), p.0)),
            latest: view
                .latest
                .as_ref()
                .map(|(e, p, ended)| (e.as_str().to_owned(), p.0, *ended)),
            steps,
            last_message: view
                .last_message
                .as_ref()
                .map(|(e, p)| (e.as_str().to_owned(), p.0)),
            inputs: InputsFoldState::from_inputs(&view.inputs),
            accepted_at,
            last_effect: view.last_effect.map(|p| p.0),
            last_progress_at_ms: view.last_progress_at_ms,
        }
    }

    fn into_view(self) -> Result<SessionView, FoldSnapshotError> {
        let steps = self
            .steps
            .into_iter()
            .map(|(c, s)| Ok((CommandId(c), s.into_steps()?)))
            .collect::<Result<HashMap<_, _>, _>>()?;
        let recorded_head = self
            .recorded_head
            .map(|(c, p)| {
                CommitId::new(c)
                    .map(|id| (id, GlobalPosition(p)))
                    .map_err(|e| FoldSnapshotError::Body(e.to_string()))
            })
            .transpose()?;
        let latest = self
            .latest
            .map(|(e, p, ended)| Ok((parse_execution(&e)?, GlobalPosition(p), ended)))
            .transpose()?;
        let last_message = self
            .last_message
            .map(|(e, p)| parse_exec_pos(&e, p))
            .transpose()?;
        let active = self
            .active
            .map(|s| s.into_active(&self.engine))
            .transpose()?;
        Ok(SessionView {
            agent_id: self.agent_id,
            unfinished: self.unfinished.into_iter().map(CommandId).collect(),
            native: self.native,
            seen_claude_events: self.seen_claude_events.into_iter().collect(),
            natives: self.natives.into_iter().collect(),
            transcript_read: self.transcript_read,
            model: self.model,
            engine: self.engine,
            model_label: self.model_label,
            active,
            recorded_head,
            latest,
            steps,
            last_message,
            inputs: self.inputs.into_inputs()?,
            accepted_at: self
                .accepted_at
                .into_iter()
                .map(|(c, p)| (CommandId(c), GlobalPosition(p)))
                .collect(),
            last_effect: self.last_effect.map(GlobalPosition),
            last_progress_at_ms: self.last_progress_at_ms,
        })
    }
}

impl ActiveFoldState {
    fn from_active(active: &Active) -> Self {
        let mut preexisting_natives: Vec<String> =
            active.preexisting_natives.iter().cloned().collect();
        preexisting_natives.sort_unstable();
        Self {
            execution_id: active.execution_id.as_str().to_owned(),
            workspace: active.workspace.as_str().to_owned(),
            checkpoint: active.checkpoint,
            reported_end: active.reported_end,
            unmounting: active.unmounting,
            started_at: active.started_at,
            binding: match &active.follow.binding {
                Binding::Unbound => BindingFold::Unbound {},
                Binding::Bound(native) => BindingFold::Bound {
                    native: native.clone(),
                },
            },
            screen: active.follow.screen,
            keyed_seq: active.follow.keyed_seq,
            end_failures: active.follow.end_failures,
            offset: active.follow.offset,
            tail: active.follow.tail.clone(),
            cursor: LineCursorFold::from_cursor(&active.follow.cursor),
            preexisting_natives,
        }
    }

    fn into_active(self, engine: &str) -> Result<Active, FoldSnapshotError> {
        let binding = match self.binding {
            BindingFold::Unbound {} => Binding::Unbound,
            BindingFold::Bound { native } => Binding::Bound(native),
        };
        Ok(Active {
            execution_id: parse_execution(&self.execution_id)?,
            workspace: parse_workspace(&self.workspace)?,
            driver: driver_or_default(engine),
            checkpoint: self.checkpoint,
            reported_end: self.reported_end,
            unmounting: self.unmounting,
            follow: Follow {
                offset: self.offset,
                screen: self.screen,
                binding,
                keyed_seq: self.keyed_seq,
                end_failures: self.end_failures,
                cursor: self.cursor.into_cursor(),
                tail: self.tail,
                ..Follow::default()
            },
            started_at: self.started_at,
            preexisting_natives: self.preexisting_natives.into_iter().collect(),
        })
    }
}

fn encode_envelope(state: &SessionFoldState, session: &str, last_event_id: u64) -> Vec<u8> {
    let body = serde_json::to_vec(state).expect("the fold state serializes: no floats");
    let digest = sha256_hex(&body);
    let mut bytes = format!(
        "{HEADER_PREFIX}{FOLD_SNAPSHOT_VERSION} {session} {last_event_id} sha256:{digest}\n"
    )
    .into_bytes();
    bytes.extend_from_slice(&body);
    bytes
}

#[derive(Debug)]
struct DecodedSnapshot {
    /// The watermark the fold reached.
    last_event_id: u64,
    /// The restored fold state.
    state: SessionFoldState,
}

fn decode_envelope(
    bytes: &[u8],
    expected_session: &str,
) -> Result<DecodedSnapshot, FoldSnapshotError> {
    let newline = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or(FoldSnapshotError::BadHeader)?;
    let header =
        std::str::from_utf8(&bytes[..newline]).map_err(|_| FoldSnapshotError::BadHeader)?;
    let body = &bytes[newline + 1..];
    let fields: Vec<&str> = header
        .strip_prefix(HEADER_PREFIX)
        .ok_or(FoldSnapshotError::BadHeader)?
        .split(' ')
        .collect();
    let [version, session, last_event_id, digest] = fields.as_slice() else {
        return Err(FoldSnapshotError::BadHeader);
    };
    let version: u32 = version.parse().map_err(|_| FoldSnapshotError::BadHeader)?;
    if version != FOLD_SNAPSHOT_VERSION {
        return Err(FoldSnapshotError::Version {
            found: version,
            expected: FOLD_SNAPSHOT_VERSION,
        });
    }
    if *session != expected_session {
        return Err(FoldSnapshotError::WrongSession {
            expected: expected_session.to_owned(),
            actual: (*session).to_owned(),
        });
    }
    let last_event_id: u64 = last_event_id
        .parse()
        .map_err(|_| FoldSnapshotError::BadHeader)?;
    let expected_digest = digest
        .strip_prefix("sha256:")
        .ok_or(FoldSnapshotError::BadHeader)?;
    if expected_digest != sha256_hex(body) {
        return Err(FoldSnapshotError::DigestMismatch);
    }
    let state: SessionFoldState =
        serde_json::from_slice(body).map_err(|error| FoldSnapshotError::Body(error.to_string()))?;
    Ok(DecodedSnapshot {
        last_event_id,
        state,
    })
}

impl Bridge {
    /// Persist per-session fold snapshots to `store` on every cold start and
    #[must_use]
    pub fn with_fold_snapshot_store(mut self, store: Arc<dyn SessionFoldSnapshotStore>) -> Self {
        self.fold_snapshots = Some(store);
        self
    }

    /// Override the periodic snapshot flush interval (tests and the
    #[must_use]
    pub fn with_fold_snapshot_flush_interval(mut self, interval: Duration) -> Self {
        self.fold_flush_interval = interval;
        self
    }

    pub(super) fn restore_fold_snapshots(&mut self) -> Result<(), StoreError> {
        let Some(store) = self.fold_snapshots.clone() else {
            return Ok(());
        };
        let rows = store.load_fold_snapshots()?;
        for row in rows {
            if row.fold_version != FOLD_SNAPSHOT_VERSION {
                eprintln!(
                    "spawn: fold snapshot for {} refused: version {} (this build {}); \
                     folding the session from event 0",
                    row.session_id, row.fold_version, FOLD_SNAPSHOT_VERSION
                );
                continue;
            }
            let decoded = decode_envelope(&row.payload, &row.session_id).and_then(|decoded| {
                if decoded.last_event_id != row.last_event_id {
                    return Err(FoldSnapshotError::BadHeader);
                }
                decoded.state.into_view()
            });
            let view = match decoded {
                Ok(view) => view,
                Err(error) => {
                    eprintln!(
                        "spawn: fold snapshot for {} refused: {error}; folding the session \
                         from event 0 and refreshing the snapshot",
                        row.session_id
                    );
                    if let Err(error) = store.discard_corrupt_fold_snapshot(&row) {
                        eprintln!("spawn: cannot discard damaged snapshot: {error}");
                    }
                    continue;
                }
            };
            let session = match SessionId::new(row.session_id.as_str()) {
                Ok(session) => session,
                Err(error) => {
                    eprintln!(
                        "spawn: fold snapshot for {} refused: {error}; full replay",
                        row.session_id
                    );
                    continue;
                }
            };
            let watermark = row.last_event_id;
            self.fold_flushed_watermark
                .insert(session.clone(), watermark);
            self.sessions.insert(session.clone(), view);
            self.fold_watermarks.insert(session.clone(), watermark);
            self.session_watermark.insert(session, watermark);
        }
        Ok(())
    }

    pub(super) fn fold_snapshot_covers(&self, record: &crate::event::EventRecord) -> bool {
        self.fold_watermarks
            .get(&record.event.session_id)
            .is_some_and(|watermark| record.position.0 <= *watermark)
    }

    pub(super) fn note_session_watermark(&mut self, record: &crate::event::EventRecord) {
        let session = record.event.session_id.clone();
        self.session_watermark
            .entry(session)
            .and_modify(|watermark| *watermark = (*watermark).max(record.position.0))
            .or_insert(record.position.0);
    }

    pub(super) fn flush_fold_snapshots(&mut self, periodic: bool) -> Result<usize, StoreError> {
        let Some(store) = self.fold_snapshots.clone() else {
            return Ok(0);
        };
        let now = self.clock.now().0;
        if periodic {
            let interval_ms =
                u64::try_from(self.fold_flush_interval.as_millis()).unwrap_or(u64::MAX);
            let elapsed = u64::try_from(now.saturating_sub(self.fold_last_flush_ms)).unwrap_or(0);
            if elapsed < interval_ms {
                return Ok(0);
            }
        }
        self.fold_last_flush_ms = now;

        let pending: Vec<(SessionId, u64)> = self
            .sessions
            .keys()
            .map(|session| {
                let watermark = self.session_watermark.get(session).copied().unwrap_or(0);
                (session.clone(), watermark)
            })
            .collect();
        let mut written = 0;
        for (session, watermark) in pending {
            if self
                .fold_flushed_watermark
                .get(&session)
                .is_some_and(|flushed| *flushed >= watermark)
            {
                continue;
            }
            let Some(view) = self.sessions.get(&session) else {
                continue;
            };
            let state = SessionFoldState::from_view(view);
            let payload = encode_envelope(&state, session.as_str(), watermark);
            store.upsert_fold_snapshot(&FoldSnapshotRow {
                session_id: session.as_str().to_owned(),
                fold_version: FOLD_SNAPSHOT_VERSION,
                last_event_id: watermark,
                payload,
            })?;
            self.fold_flushed_watermark.insert(session, watermark);
            written += 1;
        }
        Ok(written)
    }

    /// A deterministic fingerprint of every session's fold state as the
    pub fn fold_fingerprint(&self) -> String {
        let mut entries: Vec<(String, Vec<u8>)> = self
            .sessions
            .iter()
            .map(|(session, view)| {
                let state = SessionFoldState::from_view(view);
                let body = serde_json::to_vec(&state).expect("fold state serializes");
                (session.as_str().to_owned(), body)
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let mut canonical = Vec::new();
        for (session, body) in &entries {
            canonical.extend_from_slice(&(session.len() as u64).to_le_bytes());
            canonical.extend_from_slice(session.as_bytes());
            canonical.extend_from_slice(&(body.len() as u64).to_le_bytes());
            canonical.extend_from_slice(body);
        }
        sha256_hex(&canonical)
    }
}

#[cfg(test)]
#[path = "fold_snapshot_tests.rs"]
mod tests;
