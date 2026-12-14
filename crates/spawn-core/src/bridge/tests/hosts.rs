#![cfg(test)]
//! Pane fixtures and a terminal host that counts its calls ([`Counted`]).

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::id::{TerminalName, WorkspaceId};
use crate::memory::MemoryStore;
use crate::port::{Launch, TerminalError, TerminalHost};

/// A pane at the input box, as the screen reader draws it.
pub(super) const READY: &str = "❯ \n  deepseek-ai/DeepSeek-V4.1-Flash · 余量未知 · 249 tok/s";

/// A pane of a turn that runs.
pub(super) const BUSY: &str = "✽ Effecting… (esc to interrupt)\n❯ \n  model line";

/// The memory terminal, counting the panes it is asked for.
pub(super) struct Counted {
    pub(super) inner: Arc<MemoryStore>,
    pub(super) captures: Mutex<usize>,
    pub(super) delayed: Mutex<HashSet<TerminalName>>,
    pub(super) keys: Mutex<Vec<String>>,
    /// Every path passed to [`TerminalHost::read_from`], in call order:
    /// tests count transcript reads separately from the exit-file reads.
    pub(super) read_paths: Mutex<Vec<String>>,
    /// While true, no runner can be looked up: the terminal server fails.
    pub(super) runner_fails: std::sync::atomic::AtomicBool,
    /// How many of the next runner lookups fail (a transient failure: the
    /// fleet's one call is one lookup of each terminal).
    pub(super) runner_failures: AtomicUsize,
    /// While true, no engine can be killed: it keeps running.
    pub(super) kill_fails: std::sync::atomic::AtomicBool,
}

impl Counted {
    pub(super) fn over(inner: Arc<MemoryStore>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            captures: Mutex::new(0),
            delayed: Mutex::new(HashSet::new()),
            keys: Mutex::new(Vec::new()),
            read_paths: Mutex::new(Vec::new()),
            runner_fails: std::sync::atomic::AtomicBool::new(false),
            runner_failures: AtomicUsize::new(0),
            kill_fails: std::sync::atomic::AtomicBool::new(false),
        })
    }
}

impl TerminalHost for Counted {
    fn start(&self, launch: &Launch) -> Result<(), TerminalError> {
        self.inner.start(launch)
    }
    fn stage_text(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        text: &str,
    ) -> Result<(), TerminalError> {
        self.inner.stage_text(terminal, workspace, text)
    }
    fn submit_staged(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<(), TerminalError> {
        self.inner.submit_staged(terminal, workspace)
    }
    fn send_keys(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        keys: &[&str],
    ) -> Result<(), TerminalError> {
        self.keys
            .lock()
            .expect("keys")
            .extend(keys.iter().map(|key| (*key).to_string()));
        self.inner.send_keys(terminal, workspace, keys)
    }
    fn is_alive(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<bool, TerminalError> {
        self.inner.is_alive(terminal, workspace)
    }
    fn runner(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<crate::port::Runner, TerminalError> {
        let transient = self
            .runner_failures
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        if transient || self.runner_fails.load(Ordering::SeqCst) {
            return Err(TerminalError(
                "the terminal server did not answer".to_string(),
            ));
        }
        self.inner.runner(terminal, workspace)
    }
    fn capture_tail(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        lines: usize,
    ) -> Result<String, TerminalError> {
        *self.captures.lock().expect("lock") += 1;
        if self.delayed.lock().expect("delayed").remove(terminal) {
            return Ok(BUSY.to_string());
        }
        self.inner.capture_tail(terminal, workspace, lines)
    }
    fn capture_snapshot(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<Option<crate::tui::TuiSnapshot>, TerminalError> {
        if self.delayed.lock().expect("delayed").contains(terminal) {
            return Ok(None);
        }
        let snap = self.inner.capture_snapshot(terminal, workspace)?;
        if snap.is_some() {
            *self.captures.lock().expect("lock") += 1;
        }
        Ok(snap)
    }
    fn send_key_chords(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        keys: &crate::tui::KeyChordSequence,
        expected_guard: Option<crate::port::KeyGuard>,
    ) -> Result<(), crate::port::KeySendError> {
        self.inner
            .send_key_chords(terminal, workspace, keys, expected_guard)?;
        self.keys.lock().expect("keys").extend(
            keys.as_slice()
                .iter()
                .map(crate::tui::KeyChord::to_legacy_tmux_name),
        );
        Ok(())
    }
    fn read_from(
        &self,
        workspace: &WorkspaceId,
        path: &str,
        offset: u64,
    ) -> Result<Option<Vec<u8>>, TerminalError> {
        self.read_paths
            .lock()
            .expect("read paths lock")
            .push(path.to_string());
        self.inner.read_from(workspace, path, offset)
    }
    fn write_new(
        &self,
        workspace: &WorkspaceId,
        path: &str,
        bytes: &[u8],
    ) -> Result<bool, TerminalError> {
        self.inner.write_new(workspace, path, bytes)
    }
    fn terminate(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<(), TerminalError> {
        if self.kill_fails.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(TerminalError("the engine would not die".to_string()));
        }
        self.inner.terminate(terminal, workspace)
    }
}
