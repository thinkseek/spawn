#![cfg(test)]

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use super::agy_rig::{
    AGY_HOME, agy_config, agy_natives, agy_reading, agy_transcript, agy_user_line, submit_agy_start,
};
use super::fakes::RecordedQueue;
use super::hosts::{READY, Witnessed};
use super::rig::{command_outcome, drive_work, resumable_session, submit_resumable_start};
use super::{Bridge, BridgeConfig};
use crate::command::Outcome;
use crate::id::SessionId;
use crate::memory::MemoryStore;
use crate::port::{BridgeShard, CommandQueue, ShardPartition, StoreError};
use crate::time::{ManualClock, Timestamp};

#[test]
fn bridge_shard_partitions_1000_sessions_disjointly_and_validates_strictly() {
    let sessions: Vec<SessionId> = (0..1_000)
        .map(|i| SessionId::new(format!("session_shard_{i:04}")).expect("session id"))
        .collect();

    for session in &sessions {
        assert!(BridgeShard::All.owns_session(session));
    }

    for total in [1_u16, 4, 7, 16] {
        let shards: Vec<BridgeShard> = (0..total)
            .map(|index| BridgeShard::partition(index, total).expect("valid partition"))
            .collect();
        let mut counts = vec![0usize; usize::from(total)];
        for session in &sessions {
            let owners: Vec<u16> = (0..total)
                .filter(|&index| shards[usize::from(index)].owns_session(session))
                .collect();
            assert_eq!(
                owners.len(),
                1,
                "{session} under total={total} had owners {owners:?}"
            );
            let owner = owners[0];
            counts[usize::from(owner)] += 1;
            assert!(
                BridgeShard::parse(&format!("{owner}/{total}"))
                    .expect("parse")
                    .owns_session(session)
            );
        }
        assert_eq!(counts.iter().sum::<usize>(), sessions.len());
        if total >= 4 {
            for (index, count) in counts.iter().enumerate() {
                assert!(
                    *count > 0,
                    "expected non-empty bucket for shard {index}/{total}: {counts:?}"
                );
            }
        }
    }

    assert_eq!(
        BridgeShard::parse("2/4"),
        Ok(BridgeShard::partition(2, 4).expect("valid partition"))
    );
    let one_of_four = ShardPartition::new(1, 4).expect("valid partition");
    assert_eq!(one_of_four.index(), 1);
    assert_eq!(one_of_four.total(), 4);
    assert_eq!(one_of_four.to_string(), "1/4");
    assert_eq!(BridgeShard::All.to_string(), "all");
    assert_eq!(BridgeShard::Partition(one_of_four).to_string(), "1/4");
    assert!(ShardPartition::new(0, 0).is_err());
    assert!(ShardPartition::new(2, 2).is_err());
    assert!(BridgeShard::partition(0, 0).is_err());
    assert!(BridgeShard::partition(4, 4).is_err());

    for bad in [
        "",
        "   ",
        "0",
        "0/0",
        "1/0",
        "4/4",
        "5/4",
        "-1/4",
        "+0/4",
        "0/+4",
        "0/",
        "/4",
        "0/4/1",
        "0 / 4",
        "abc/4",
        "0/xyz",
        "65536/65537",
    ] {
        assert!(
            BridgeShard::parse(bad).is_err(),
            "expected BridgeShard::parse({bad:?}) to fail closed"
        );
    }
}

#[test]
fn adversarial_shard_rejects_surrounding_whitespace() {
    for bad in [
        " 0/2 ", " 2/4 ", " 0/2", "0/2 ", "0 /2", "0/ 2", "\t0/2", "0/2\n", "0/2\r",
    ] {
        assert!(
            BridgeShard::parse(bad).is_err(),
            "BridgeShard::parse({bad:?}) must reject whitespace strictly"
        );
    }
}

#[test]
fn adversarial_bridge_rejects_invalid_config_fail_closed() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let invalidators: [fn(&mut BridgeConfig); 6] = [
        |cfg| cfg.worker = "   ".to_string(),
        |cfg| cfg.max_commands_per_tick = 0,
        |cfg| cfg.backstops_per_pass = 0,
        |cfg| cfg.max_concurrent_mounts = 0,
        |cfg| cfg.max_concurrent_checkpoints = 0,
        |cfg| cfg.session_scan_limit = 0,
    ];
    for mutate in invalidators {
        let mut cfg = BridgeConfig::new("tester");
        mutate(&mut cfg);
        let mut bridge = Bridge::new(
            store.clone(),
            store.clone(),
            store.clone(),
            store.clone(),
            cfg,
        )
        .with_clock(clock.clone());
        assert!(matches!(bridge.recover(), Err(StoreError::Rejected(_))));
        assert!(matches!(bridge.work(), Err(StoreError::Rejected(_))));
        assert!(matches!(bridge.poll(), Err(StoreError::Rejected(_))));
    }
}

#[test]
fn session_scan_discovers_more_than_64_conversations_without_truncation() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let host = Witnessed::over(store.clone());
    host.set(agy_reading(Some("agy"), crate::port::AgentStatus::Idle, 1));
    let brain = format!("{AGY_HOME}/brain");
    let decoys: Vec<String> = (0..249)
        .map(|i| format!("cccccccc-0000-4000-8000-{i:012}"))
        .collect();
    for conversation in &decoys {
        store.append_file(&agy_transcript(conversation), &agy_user_line("decoy"));
    }
    let pre_refs: Vec<&str> = decoys.iter().map(String::as_str).collect();
    host.set_dirs(&brain, &pre_refs);

    let id = submit_agy_start(&store, "hello");
    let cfg = agy_config(Some("gemini-3.8-flash-low"));
    assert!(
        cfg.session_scan_limit >= 4096,
        "default scan limit must exceed 64, got {}",
        cfg.session_scan_limit
    );
    let mut bridge = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        host.clone(),
        cfg,
    )
    .with_clock(clock.clone());
    drive_work(&mut bridge, &store, || {
        command_outcome(&store, id).is_some()
    });
    assert_eq!(command_outcome(&store, id), Some(Outcome::Succeeded));

    let ours = "dddddddd-0000-4000-8000-000000000249";
    store.append_file(
        &agy_transcript(ours),
        &agy_user_line(&crate::message::marked("hello", id, true)),
    );
    let mut all_refs = pre_refs;
    all_refs.push(ours);
    assert_eq!(all_refs.len(), 250);
    host.set_dirs(&brain, &all_refs);
    clock.advance(Duration::from_secs(3));
    bridge
        .poll()
        .expect("poll discovers conversation at index 249");
    assert_eq!(
        agy_natives(&store),
        vec![(
            "agy".to_string(),
            ours.to_string(),
            Some(agy_transcript(ours))
        )]
    );
}

#[test]
fn sharded_bridges_partition_120_sessions_with_zero_overlap() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let mut cmd_session = HashMap::new();
    for number in 1..=120_u64 {
        let cmd = submit_resumable_start(&store, number, "", READY);
        cmd_session.insert(cmd, resumable_session(number));
    }
    let shards: Vec<BridgeShard> = (0..4)
        .map(|idx| BridgeShard::partition(idx, 4).expect("shard"))
        .collect();
    let mut bridges: Vec<Bridge> = shards
        .iter()
        .enumerate()
        .map(|(idx, shard)| {
            let mut config = BridgeConfig::new(&format!("worker-{idx}"));
            config.max_commands_per_tick = 16;
            config.shard = *shard;
            Bridge::new(
                store.clone(),
                store.clone(),
                store.clone(),
                store.clone(),
                config,
            )
            .with_clock(clock.clone())
        })
        .collect();

    let mut handled_by_shard = vec![Vec::new(); 4];
    for step in 0..80 {
        for (idx, bridge) in bridges.iter_mut().enumerate() {
            let report = bridge.tick().expect("sharded tick");
            handled_by_shard[idx].extend(report.command_ids);
        }
        if cmd_session
            .keys()
            .all(|cmd| command_outcome(&store, *cmd) == Some(Outcome::Succeeded))
        {
            break;
        }
        clock.advance(Duration::from_millis(50));
        assert!(step < 79, "120 sharded starts did not converge");
    }

    let mut seen = BTreeSet::new();
    for (idx, cmds) in handled_by_shard.iter().enumerate() {
        for cmd in cmds {
            let sess = &cmd_session[cmd];
            assert!(
                shards[idx].owns_session(sess),
                "wrong shard {idx} for {sess}"
            );
            if command_outcome(&store, *cmd) == Some(Outcome::Succeeded) {
                seen.insert(*cmd);
            }
        }
    }
    assert_eq!(seen.len(), 120);
}

#[test]
fn sharded_bridge_immediately_releases_foreign_claims() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let s1 = (1000..2000_u64)
        .find(|n| {
            BridgeShard::partition(1, 2)
                .expect("s1")
                .owns_session(&resumable_session(*n))
        })
        .expect("session for shard 1");
    let foreign_cmd = submit_resumable_start(&store, s1, "", READY);
    let mut s0_cfg = BridgeConfig::new("only-s0");
    s0_cfg.shard = BridgeShard::partition(0, 2).expect("s0");
    let mut b0 = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        s0_cfg,
    )
    .with_clock(clock.clone());
    let (r0, left0) = b0.work().expect("b0 work");
    assert_eq!(r0.commands, 0);
    assert!(!left0);

    let mut s1_cfg = BridgeConfig::new("only-s1");
    s1_cfg.shard = BridgeShard::partition(1, 2).expect("s1");
    let mut b1 = Bridge::new(
        store.clone(),
        store.clone(),
        store.clone(),
        store.clone(),
        s1_cfg,
    )
    .with_clock(clock);
    drive_work(&mut b1, &store, || {
        command_outcome(&store, foreign_cmd).is_some()
    });
    assert_eq!(
        command_outcome(&store, foreign_cmd),
        Some(Outcome::Succeeded)
    );
}

#[test]
fn adversarial_shard_zero_handles_owned_command_behind_1025_foreign_head_commands() {
    let clock = Arc::new(ManualClock::new(Timestamp(1_000)));
    let store = Arc::new(MemoryStore::new("shop", clock.clone()));
    let recorded = RecordedQueue::new(store.clone());
    let shard_zero = BridgeShard::partition(0, 2).expect("0/2");
    let shard_one = BridgeShard::partition(1, 2).expect("1/2");

    let foreign_numbers: Vec<u64> = (1..1_000_000_u64)
        .filter(|n| shard_one.owns_session(&resumable_session(*n)))
        .take(1_025)
        .collect();
    assert_eq!(foreign_numbers.len(), 1_025);

    let mut foreign_ids = Vec::with_capacity(1_025);
    for n in foreign_numbers {
        foreign_ids.push(submit_resumable_start(&store, n, "", READY));
    }
    let owned_number = (1..1_000_000_u64)
        .find(|n| shard_zero.owns_session(&resumable_session(*n)))
        .expect("0/2 session");
    let owned_cmd = submit_resumable_start(&store, owned_number, "", READY);

    let mut s0_cfg = BridgeConfig::new("only-s0");
    s0_cfg.shard = shard_zero;
    s0_cfg.max_commands_per_tick = 1;
    let mut b0 = Bridge::new(
        store.clone(),
        recorded.clone(),
        store.clone(),
        store.clone(),
        s0_cfg,
    )
    .with_clock(clock.clone());

    let report = b0
        .tick()
        .expect("single tick handles 0/2 behind 1025 1/2 commands");
    assert_eq!(report.commands, 1);
    assert_eq!(report.command_ids, vec![owned_cmd]);

    let releases = recorded.take_releases();
    assert!(
        releases.iter().all(|(id, _)| *id == owned_cmd),
        "no foreign 1/2 command may be leased or released: {releases:?}"
    );

    drive_work(&mut b0, &store, || {
        command_outcome(&store, owned_cmd).is_some()
    });
    assert_eq!(command_outcome(&store, owned_cmd), Some(Outcome::Succeeded));
    assert!(
        store
            .claim_for_shard("verifier-s0", Duration::from_mins(1), shard_zero)
            .expect("claim 0/2")
            .is_none()
    );

    let mut claimed_foreign = Vec::with_capacity(1_025);
    for _ in 0..1_025 {
        let claimed = store
            .claim_for_shard("verifier-s1", Duration::from_mins(1), shard_one)
            .expect("claim 1/2")
            .expect("each of the 1025 foreign commands remains untouched");
        assert_eq!(
            claimed.attempt, 1,
            "foreign command {} must never have been leased before",
            claimed.command_id
        );
        claimed_foreign.push(claimed.command_id);
    }
    assert_eq!(claimed_foreign, foreign_ids);
    assert!(
        store
            .claim_for_shard("verifier-s1", Duration::from_mins(1), shard_one)
            .expect("claim 1/2 exhausted")
            .is_none()
    );
}
