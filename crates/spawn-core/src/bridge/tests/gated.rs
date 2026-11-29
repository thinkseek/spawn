#![cfg(test)]
//! A workspace store whose mounts and unmounts wait at gates the test
//! opens ([`GatedMounts`]).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::id::{BranchName, WorkspaceId};
use crate::memory::MemoryStore;
use crate::port::{Branch, Commit, WorkspaceError, WorkspaceStore};

type UnmountHook = Box<dyn FnOnce() + Send>;

/// A workspace store whose selected mounts wait at a test gate. It also
/// counts the largest number of mount calls simultaneously in flight.
pub(super) struct GatedMounts {
    pub(super) inner: Arc<MemoryStore>,
    pub(super) held: Mutex<HashSet<BranchName>>,
    pub(super) moved: Condvar,
    pub(super) active: AtomicUsize,
    pub(super) peak: AtomicUsize,
    pub(super) calls: AtomicUsize,
    pub(super) completed: AtomicUsize,
    pub(super) fail_unmounts: AtomicBool,
    pub(super) check_ready_after_gate: AtomicBool,
    preset_mounts: Mutex<HashMap<BranchName, WorkspaceId>>,
    canonical_aliases: Mutex<HashMap<WorkspaceId, WorkspaceId>>,
    before_unmount_ready: Mutex<Option<UnmountHook>>,
}

impl GatedMounts {
    pub(super) fn new(inner: Arc<MemoryStore>) -> Self {
        Self {
            inner,
            held: Mutex::new(HashSet::new()),
            moved: Condvar::new(),
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
            completed: AtomicUsize::new(0),
            fail_unmounts: AtomicBool::new(false),
            check_ready_after_gate: AtomicBool::new(false),
            preset_mounts: Mutex::new(HashMap::new()),
            canonical_aliases: Mutex::new(HashMap::new()),
            before_unmount_ready: Mutex::new(None),
        }
    }

    pub(super) fn on_unmount_before_ready(&self, hook: impl FnOnce() + Send + 'static) {
        *self.before_unmount_ready.lock().expect("hook") = Some(Box::new(hook));
    }

    pub(super) fn check_ready_after_gate(&self, enabled: bool) {
        self.check_ready_after_gate.store(enabled, Ordering::SeqCst);
    }

    fn mount_with(
        &self,
        branch: &BranchName,
        ready: Option<&dyn Fn() -> Result<(), String>>,
    ) -> Result<WorkspaceId, WorkspaceError> {
        let check_after = self.check_ready_after_gate.load(Ordering::SeqCst);
        if !check_after
            && let Some(ready) = ready
            && let Err(why) = ready()
        {
            return Err(WorkspaceError::Refused {
                code: crate::port::MOUNT_CANCELLED.to_string(),
                message: why,
            });
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(active, Ordering::SeqCst);
        let mut held = self.held.lock().expect("held");
        // Under the gate's lock, so a test waiting on the counters
        // cannot miss this call reaching the gate.
        self.moved.notify_all();
        while held.contains(branch) {
            held = self.moved.wait(held).expect("held");
        }
        drop(held);
        if check_after
            && let Some(ready) = ready
            && let Err(why) = ready()
        {
            self.finished();
            return Err(WorkspaceError::Refused {
                code: crate::port::MOUNT_CANCELLED.to_string(),
                message: why,
            });
        }
        let mounted = self
            .preset_mounts
            .lock()
            .expect("preset")
            .remove(branch)
            .map_or_else(|| self.inner.mount(branch), Ok);
        self.finished();
        mounted
    }

    /// A mount call left the gate: counted, and any test waiting on the
    /// counters told, under the gate's lock.
    pub(super) fn finished(&self) {
        let _held = self.held.lock().expect("held");
        self.active.fetch_sub(1, Ordering::SeqCst);
        self.completed.fetch_add(1, Ordering::SeqCst);
        self.moved.notify_all();
    }

    /// Block until the mount workers' counters (`calls` at the gate,
    /// `completed` past it) read as `until` says: a condvar wait on the
    /// workers themselves, never on the clock or a number of passes.
    /// The real-time bound only turns a hang into a failure.
    pub(super) fn wait_for(&self, what: &str, until: impl Fn(&Self) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_mins(2);
        let mut held = self.held.lock().expect("held");
        while !until(self) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                // Unlocked first: a panic holding the gate would poison
                // it, and `ReleaseMounts`' drop would panic again.
                drop(held);
                panic!("the mount workers never reached: {what}");
            }
            held = self.moved.wait_timeout(held, left).expect("held").0;
        }
    }

    pub(super) fn preset_mount(&self, branch: BranchName, workspace: WorkspaceId) {
        self.preset_mounts
            .lock()
            .expect("preset")
            .insert(branch, workspace);
    }

    pub(super) fn canonical_alias(&self, alias: WorkspaceId, canonical: WorkspaceId) {
        self.canonical_aliases
            .lock()
            .expect("canonical")
            .insert(alias, canonical);
    }

    pub(super) fn fail_unmounts(&self, fail: bool) {
        self.fail_unmounts.store(fail, Ordering::SeqCst);
    }

    pub(super) fn hold(&self, branch: BranchName) {
        self.held.lock().expect("held").insert(branch);
    }

    pub(super) fn release(&self, branch: &BranchName) {
        self.held.lock().expect("held").remove(branch);
        self.moved.notify_all();
    }

    pub(super) fn release_all(&self) {
        self.held.lock().expect("held").clear();
        self.moved.notify_all();
    }
}

pub(super) struct ReleaseMounts<'a>(pub(super) &'a GatedMounts);

impl Drop for ReleaseMounts<'_> {
    fn drop(&mut self) {
        self.0.release_all();
    }
}

impl WorkspaceStore for GatedMounts {
    fn project(&self) -> &str {
        self.inner.project()
    }

    fn ensure_branch(
        &self,
        branch: &BranchName,
        from: Option<&str>,
    ) -> Result<Branch, WorkspaceError> {
        self.inner.ensure_branch(branch, from)
    }

    fn mount(&self, branch: &BranchName) -> Result<WorkspaceId, WorkspaceError> {
        self.mount_with(branch, None)
    }

    fn mount_when(
        &self,
        branch: &BranchName,
        ready: &dyn Fn() -> Result<(), String>,
    ) -> Result<WorkspaceId, WorkspaceError> {
        self.mount_with(branch, Some(ready))
    }

    fn commit(&self, workspace: &WorkspaceId, message: &str) -> Result<Commit, WorkspaceError> {
        self.inner.commit(workspace, message)
    }

    fn unmount(&self, workspace: &WorkspaceId) -> Result<(), WorkspaceError> {
        if self.fail_unmounts.load(Ordering::SeqCst) {
            return Err(WorkspaceError::Unavailable(
                "transient unmount failure".to_string(),
            ));
        }
        self.inner.unmount(workspace)
    }

    fn unmount_when(
        &self,
        workspace: &WorkspaceId,
        ready: &dyn Fn() -> Result<(), WorkspaceError>,
    ) -> Result<(), WorkspaceError> {
        let hook = self.before_unmount_ready.lock().expect("hook").take();
        if let Some(hook) = hook {
            hook();
        }
        ready()?;
        self.unmount(workspace)
    }

    fn is_mounted(&self, workspace: &WorkspaceId) -> bool {
        self.inner.is_mounted(workspace)
    }

    fn canonical(&self, workspace: &WorkspaceId) -> WorkspaceId {
        self.canonical_aliases
            .lock()
            .expect("canonical")
            .get(workspace)
            .cloned()
            .unwrap_or_else(|| self.inner.canonical(workspace))
    }

    fn notices(&self, workspace: &WorkspaceId) -> Vec<String> {
        self.inner.notices(workspace)
    }

    fn notices_told(&self, workspace: &WorkspaceId, notices: &[String]) {
        self.inner.notices_told(workspace, notices);
    }

    fn branch_head(
        &self,
        branch: &BranchName,
    ) -> Result<Option<crate::id::CommitId>, WorkspaceError> {
        self.inner.branch_head(branch)
    }
}
