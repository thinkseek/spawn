#![cfg(test)]

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::fakes::ConcurrentCommits;
use super::gated::{GatedMounts, ReleaseMounts};
use super::hosts::{Counted, READY};
use super::rig::{
    command_outcome, drive_work, resumable_agent, resumable_session, submit_resumable_start,
};
use super::{Bridge, BridgeConfig};
use crate::command::Outcome;
use crate::event::{EventKind, GlobalPosition};
use crate::id::{BranchName, ExecutionId, TerminalName, WorkspaceId};
use crate::memory::{MemoryStore, MemoryWatch};
use crate::port::{
    BridgeShard, CommandQueue, EventLog, Launch, Runner, ShardCoveragePolicy, StoreError,
    TerminalError, TerminalHost,
};
use crate::time::{ManualClock, Timestamp};

struct RunnersSpy {
    inner: Arc<MemoryStore>,
    calls: Mutex<Vec<Vec<TerminalName>>>,
}

impl TerminalHost for RunnersSpy {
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
        self.inner.send_keys(terminal, workspace, keys)
    }
    fn is_alive(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<bool, TerminalError> {
        self.inner.is_alive(terminal, workspace)
    }
    fn runners(
        &self,
        terminals: &[(TerminalName, WorkspaceId)],
    ) -> Result<Vec<(TerminalName, Runner)>, TerminalError> {
        self.calls
            .lock()
            .expect("calls")
            .push(terminals.iter().map(|(name, _)| name.clone()).collect());
        self.inner.runners(terminals)
    }
    fn capture_tail(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        lines: usize,
    ) -> Result<String, TerminalError> {
        self.inner.capture_tail(terminal, workspace, lines)
    }
    fn capture_snapshot(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
    ) -> Result<Option<crate::tui::TuiSnapshot>, TerminalError> {
        self.inner.capture_snapshot(terminal, workspace)
    }
    fn send_key_chords(
        &self,
        terminal: &TerminalName,
        workspace: &WorkspaceId,
        keys: &crate::tui::KeyChordSequence,
        expected_guard: Option<crate::port::KeyGuard>,
    ) -> Result<(), crate::port::KeySendError> {
        self.inner
            .send_key_chords(terminal, workspace, keys, expected_guard)
    }
    fn read_from(
        &self,
        workspace: &WorkspaceId,
        path: &str,
        offset: u64,
    ) -> Result<Option<Vec<u8>>, TerminalError> {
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
        self.inner.terminate(terminal, workspace)
    }
}

#[test]
fn fleet_runners_filters_terminals_by_shard() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let shard_zero = BridgeShard::partition(0, 2).expect("0/2");
    let shard_one = BridgeShard::partition(1, 2).expect("1/2");

    let n0 = (1..1000_u64)
        .find(|n| shard_zero.owns_session(&resumable_session(*n)))
        .expect("s0");
    let n1 = (1..1000_u64)
        .find(|n| shard_one.owns_session(&resumable_session(*n)))
        .expect("s1");
    let c0 = submit_resumable_start(&store, n0, "", READY);
    let c1 = submit_resumable_start(&store, n1, "", READY);

    let mut setup = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        BridgeConfig::new("setup"),
    )
    .with_clock(clock.clone());
    drive_work(&mut setup, &store, || {
        command_outcome(&store, c0) == Some(Outcome::Succeeded)
            && command_outcome(&store, c1) == Some(Outcome::Succeeded)
    });
    drop(setup);

    let term0 = TerminalName::for_execution(&ExecutionId::for_command(c0));
    let spy = Arc::new(RunnersSpy {
        inner: store.clone(),
        calls: Mutex::new(Vec::new()),
    });
    let mut s0_cfg = BridgeConfig::new("shard-0");
    s0_cfg.shard = shard_zero;
    s0_cfg.watch = Some(Arc::new(MemoryWatch::new()));
    let mut b0 =
        Bridge::new(store.clone(), store.clone(), store, spy.clone(), s0_cfg).with_clock(clock);
    b0.recover().expect("recover");
    b0.poll().expect("poll");

    let calls = spy.calls.lock().expect("calls");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0], vec![term0]);
}

#[test]
fn bridge_tick_honors_configurable_max_commands_and_backstops_per_pass() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let terminal = Counted::over(store.clone());
    let watch = Arc::new(MemoryWatch::new());
    let mut config = BridgeConfig::new("tester");
    config.max_commands_per_tick = 3;
    config.backstops_per_pass = 4;
    config.watch = Some(watch);
    let mut ids = Vec::new();
    for number in 1..=6 {
        ids.push(submit_resumable_start(&store, number, "", READY));
    }
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        terminal.clone(),
        config,
    )
    .with_clock(clock.clone());

    let (first_work, left) = bridge.work().expect("capped work");
    assert_eq!(first_work.commands, 3);
    assert!(left);
    drive_work(&mut bridge, &store, || {
        ids.iter().all(|id| command_outcome(&store, *id).is_some())
    });
    bridge.poll().expect("settle first capture");
    bridge.poll().expect("settle second capture");
    let before_backstops = terminal.captures();
    clock.advance(Duration::from_secs(30));
    bridge.tick().expect("tick caps backstops to 4");
    assert_eq!(terminal.captures() - before_backstops, 4);
    bridge
        .tick()
        .expect("second tick captures remaining 2 backstops");
    assert_eq!(terminal.captures() - before_backstops, 6);
}

#[test]
fn concurrent_mount_and_checkpoint_workers_scale_past_eight() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mounts = Arc::new(GatedMounts::new(store.clone()));
    let mut ids = Vec::new();
    for number in 1..=16 {
        let id = submit_resumable_start(&store, number, "", READY);
        ids.push(id);
        mounts.hold(BranchName::for_agent(&resumable_agent(number)));
    }
    let mut mount_cfg = BridgeConfig::new("tester");
    mount_cfg.max_commands_per_tick = 64;
    mount_cfg.max_concurrent_mounts = 12;
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        mounts.clone(),
        store.clone(),
        mount_cfg,
    )
    .with_clock(clock.clone());
    let _release = ReleaseMounts(&mounts);
    drive_work(&mut bridge, &store, || {
        mounts.calls.load(Ordering::SeqCst) == 12
    });
    assert_eq!(mounts.active.load(Ordering::SeqCst), 12);
    mounts.release_all();
    drive_work(&mut bridge, &store, || {
        ids.iter().all(|id| command_outcome(&store, *id).is_some())
    });
    assert_eq!(mounts.peak.load(Ordering::SeqCst), 12);

    let cp_store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let commits = ConcurrentCommits::with_bound(cp_store.clone(), 12);
    let watch = Arc::new(MemoryWatch::new());
    let mut cp_cfg = BridgeConfig::new("tester");
    cp_cfg.max_commands_per_tick = 32;
    cp_cfg.max_concurrent_checkpoints = 12;
    cp_cfg.watch = Some(watch.clone());
    let mut cp_ids = Vec::new();
    for number in 1..=14 {
        cp_ids.push(submit_resumable_start(&cp_store, number, "", READY));
    }
    let mut cp_bridge = Bridge::new(
        cp_store.clone(),
        cp_store.clone(),
        commits.clone(),
        cp_store.clone(),
        cp_cfg,
    )
    .with_clock(clock);
    drive_work(&mut cp_bridge, &cp_store, || {
        cp_ids
            .iter()
            .all(|id| command_outcome(&cp_store, *id).is_some())
    });
    for record in cp_store
        .read_global(GlobalPosition(0), 2_000)
        .expect("read")
    {
        if let EventKind::ExecutionStarted { workspace, .. } = record.event.kind {
            cp_store.mark_dirty(&workspace);
        } else if let EventKind::NativeSessionStarted {
            transcript_path: Some(path),
            ..
        } = record.event.kind
        {
            let session_id = &record.event.session_id;
            cp_store.append_file(
                &path,
                &format!("{{\"type\":\"system\",\"subtype\":\"turn_duration\",\"uuid\":\"s-{session_id}\"}}\n"),
            );
            watch.changed(&path);
        }
    }
    let _ = cp_bridge.poll().expect("concurrent poll past 8");
    assert_eq!(commits.peak.load(Ordering::SeqCst), 12);
}

#[test]
fn sharded_bridge_rejects_mixed_totals_at_startup_and_claim() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mut s0_cfg = BridgeConfig::new("worker-s0");
    s0_cfg.shard = BridgeShard::partition(0, 2).expect("0/2");
    let mut b0 = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        s0_cfg,
    )
    .with_clock(clock.clone());
    b0.recover().expect("recover 0/2");

    for bad_shard in [BridgeShard::All, BridgeShard::partition(0, 4).expect("0/4")] {
        let mut bad_cfg = BridgeConfig::new("worker-bad");
        bad_cfg.shard = bad_shard;
        let mut bad = Bridge::new(
            store.clone(),
            store.clone(),
            store.clone(),
            store.clone(),
            bad_cfg,
        )
        .with_clock(clock.clone());
        assert!(
            matches!(bad.recover(), Err(StoreError::Rejected(_))),
            "recover with {bad_shard} must fail closed against active 2-shard worker"
        );
    }

    assert!(matches!(
        store.claim("unsharded-rogue", Duration::from_mins(1)),
        Err(StoreError::Rejected(_))
    ));
    assert!(matches!(
        store.claim_for_shard(
            "wrong-total-rogue",
            Duration::from_mins(1),
            BridgeShard::partition(0, 4).expect("0/4"),
        ),
        Err(StoreError::Rejected(_))
    ));

    // Dropping all live workers allows clean full resharding to a new shard_total.
    drop(b0);
    let (_own, _) = store
        .recover_worker_for_shard("reshard-0", BridgeShard::partition(0, 4).expect("0/4"))
        .expect("reshard after all live workers stop");
    let cov = store.shard_coverage().expect("coverage").expect("some");
    assert_eq!(cov.total, 4);
    assert_eq!(cov.present, vec![0]);
    assert_eq!(cov.missing, vec![1, 2, 3]);

    // Even without recover(), mixed claim totals fail closed on a fresh store.
    let unrecovered = Arc::new(MemoryStore::new("shop-raw", clock));
    assert!(
        unrecovered
            .claim("raw-all", Duration::from_mins(1))
            .expect("claim All")
            .is_none()
    );
    assert!(matches!(
        unrecovered.claim_for_shard(
            "raw-0-2",
            Duration::from_mins(1),
            BridgeShard::partition(0, 2).expect("0/2"),
        ),
        Err(StoreError::Rejected(_))
    ));
}

#[test]
fn sharded_bridge_rejects_duplicate_live_slot_and_gates_incomplete_shards() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let shard_zero = BridgeShard::partition(0, 2).expect("0/2");
    let shard_one = BridgeShard::partition(1, 2).expect("1/2");

    let s0_num = (1..1000_u64)
        .find(|n| shard_zero.owns_session(&resumable_session(*n)))
        .expect("0/2 session");
    let cmd_id = submit_resumable_start(&store, s0_num, "", READY);

    let mut cfg0 = BridgeConfig::new("worker-0a");
    cfg0.shard = shard_zero;
    cfg0.shard_coverage_policy = ShardCoveragePolicy::RequireComplete;
    let mut b0 = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        cfg0,
    )
    .with_clock(clock.clone());
    b0.recover().expect("recover 0/2");

    // Duplicate live worker claiming slot 0/2 under another worker name fails closed.
    let mut dup_cfg = BridgeConfig::new("worker-0b");
    dup_cfg.shard = shard_zero;
    let mut dup = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        dup_cfg,
    )
    .with_clock(clock.clone());
    assert!(matches!(dup.recover(), Err(StoreError::Rejected(_))));

    // With shard 1/2 absent, RequireComplete blocks work().
    assert!(matches!(b0.work(), Err(StoreError::Rejected(_))));
    let cov = store.shard_coverage().expect("cov").expect("some");
    assert_eq!(cov.present, vec![0]);
    assert_eq!(cov.missing, vec![1]);
    assert!(!cov.is_complete());

    // Bringing shard 1/2 online completes coverage and unblocks both Bridges.
    let mut cfg1 = BridgeConfig::new("worker-1a");
    cfg1.shard = shard_one;
    cfg1.shard_coverage_policy = ShardCoveragePolicy::RequireComplete;
    let mut b1 = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        cfg1,
    )
    .with_clock(clock);
    b1.recover().expect("recover 1/2");
    assert!(
        store
            .shard_coverage()
            .expect("cov")
            .expect("some")
            .is_complete()
    );
    drive_work(&mut b0, &store, || {
        command_outcome(&store, cmd_id) == Some(Outcome::Succeeded)
    });
    assert_eq!(command_outcome(&store, cmd_id), Some(Outcome::Succeeded));

    // Dropping shard 1/2 re-triggers RequireComplete gate, while AllowIncomplete overrides it.
    drop(b1);
    assert!(matches!(b0.work(), Err(StoreError::Rejected(_))));
    b0.config.shard_coverage_policy = ShardCoveragePolicy::AllowIncomplete;
    b0.work()
        .expect("AllowIncomplete explicitly permits partial work");
}
