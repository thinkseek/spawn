#![cfg(test)]
//! The host sweep's tiers: L0 RAM scratch by its TTL (D6's stores and
//! everything not Spawn's left alone), L1 disk scratch, the dry run against
//! `--apply`, and the RAM tier first, biggest first under memory pressure.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use super::{
    GcDecision, GcKind, HostFacts, HostSandbox, MemoryPressure, Mounts, NO_SUCH_PID, Protected,
    RAM_OLD_SECS, SkipReason, TMP_OLD_SECS, aged_tree, decision_of, sweep, write_file,
};

#[test]
fn ram_scratch_expires_by_ttl_while_d6_stores_and_non_spawn_entries_stay() {
    let sandbox = HostSandbox::new("ram_ttl");
    let ram = &sandbox.ram;
    aged_tree(&ram.join("spawn-old"), &["a.bin"], 4_096, RAM_OLD_SECS);
    aged_tree(&ram.join(".spawn-hidden"), &["x"], 10, RAM_OLD_SECS);
    aged_tree(&ram.join("spawn-fresh"), &["x"], 10, 0);
    // A fresh L1 store: branch layers, no `.d6` state yet; its name alone
    // keeps it.
    aged_tree(
        &ram.join("spawn-d6-l1"),
        &["main/upper/f"],
        10,
        RAM_OLD_SECS,
    );
    aged_tree(&ram.join("spawn-custom"), &["l1/main/f"], 10, RAM_OLD_SECS);
    aged_tree(
        &ram.join("spawn-nested"),
        &["inner/.d6/state"],
        10,
        RAM_OLD_SECS,
    );
    aged_tree(&ram.join("other-old"), &["x"], 10, RAM_OLD_SECS);
    write_file(&ram.join("spawn-shm-object"), b"shm", Some(RAM_OLD_SECS));

    // SPAWN_D6_TMPFS_ROOT=<ram>/spawn-custom/l1, as `resolve` reads it.
    let mut plan = sandbox.plan();
    plan.protected = Protected(vec![ram.join("spawn-custom/l1")]);
    let facts = HostFacts::read();

    let dry = sweep(&plan, &facts, false);
    let old = decision_of(&dry, &ram.join("spawn-old"));
    assert_eq!(old, Some(GcDecision::Skip(SkipReason::DryRun)));
    let item = dry
        .items
        .iter()
        .find(|item| item.path.ends_with("spawn-old"));
    assert_eq!(
        item.map(|item| (item.kind, item.bytes)),
        Some((GcKind::ExpiredRamScratch, 4_096))
    );
    assert!(
        ram.join("spawn-old/a.bin").exists(),
        "a dry run removes nothing"
    );

    let applied = sweep(&plan, &facts, true);
    let kept = |name: &str| decision_of(&applied, &ram.join(name));
    assert_eq!(
        kept("spawn-old"),
        Some(GcDecision::Reclaim { bytes: 4_096 })
    );
    assert_eq!(
        kept(".spawn-hidden"),
        Some(GcDecision::Reclaim { bytes: 10 })
    );
    assert_eq!(
        kept("spawn-fresh"),
        Some(GcDecision::Skip(SkipReason::WithinTtl))
    );
    for protected in ["spawn-d6-l1", "spawn-custom", "spawn-nested"] {
        assert_eq!(
            kept(protected),
            Some(GcDecision::Skip(SkipReason::OutsideAllowedRoot)),
            "{protected} is (or holds) a D6 store"
        );
        assert!(ram.join(protected).exists());
    }
    assert_eq!(kept("other-old"), None, "not Spawn's: never a candidate");
    assert_eq!(
        kept("spawn-shm-object"),
        None,
        "a file in the RAM root never is"
    );
    assert!(!ram.join("spawn-old").exists());
    assert!(!ram.join(".spawn-hidden").exists());
    assert!(ram.join("spawn-fresh/x").exists());
    assert!(ram.join("spawn-d6-l1/main/upper/f").exists());
    assert!(ram.join("other-old/x").exists());
    assert!(ram.join("spawn-shm-object").exists());
    assert_eq!(applied.reclaimed_bytes, 4_106);
}

#[test]
fn dry_run_only_reports_and_apply_reclaims_disk_scratch_logs_and_read_only_trees() {
    let sandbox = HostSandbox::new("dry_apply");
    let tmp = &sandbox.tmp;
    let gate = tmp.join("spawn-gate.old");
    let owner = format!("{NO_SUCH_PID} 12345 0000-boot pid:[4026531836]\n");
    write_file(&gate.join(".gate-owner"), owner.as_bytes(), None);
    write_file(&gate.join("candidate/.git/objects/ab/cdef"), b"blob", None);
    aged_tree(&gate, &["candidate/README"], 100, TMP_OLD_SECS);
    let objects = gate.join("candidate/.git/objects/ab");
    fs::set_permissions(&objects, fs::Permissions::from_mode(0o555)).expect("read-only objects");
    write_file(
        &tmp.join("spawn-runner.log"),
        b"log line\n",
        Some(TMP_OLD_SECS),
    );
    write_file(
        &tmp.join("spawn-runner.txt"),
        b"not a log\n",
        Some(TMP_OLD_SECS),
    );
    aged_tree(&tmp.join("notes-old"), &["x"], 10, TMP_OLD_SECS);
    let facts = HostFacts::read();
    let plan = sandbox.plan();

    let dry = sweep(&plan, &facts, false);
    assert_eq!(
        decision_of(&dry, &gate),
        Some(GcDecision::Skip(SkipReason::DryRun))
    );
    let log = tmp.join("spawn-runner.log");
    assert_eq!(
        decision_of(&dry, &log),
        Some(GcDecision::Skip(SkipReason::DryRun))
    );
    let gate_bytes = dry
        .items
        .iter()
        .find(|item| item.path.ends_with("spawn-gate.old"));
    let gate_bytes = gate_bytes.map_or(0, |item| item.bytes);
    assert_eq!(gate_bytes, owner.len() as u64 + 4 + 100);
    assert_eq!(dry.reclaimable_bytes, gate_bytes + 9);
    assert_eq!(dry.reclaimed_bytes, 0);
    assert!(gate.exists() && log.exists(), "a dry run removes nothing");

    let applied = sweep(&plan, &facts, true);
    let reclaimed = GcDecision::Reclaim { bytes: gate_bytes };
    assert_eq!(decision_of(&applied, &gate), Some(reclaimed));
    assert_eq!(
        decision_of(&applied, &log),
        Some(GcDecision::Reclaim { bytes: 9 })
    );
    assert_eq!(decision_of(&applied, &tmp.join("spawn-runner.txt")), None);
    assert_eq!(decision_of(&applied, &tmp.join("notes-old")), None);
    assert_eq!(applied.reclaimed_bytes, gate_bytes + 9);
    assert_eq!(applied.reclaimable_bytes, 0);
    assert!(!gate.exists(), "the read-only git objects went too");
    assert!(!log.exists());
    assert!(tmp.join("spawn-runner.txt").exists());
    assert!(tmp.join("notes-old/x").exists());
}

#[test]
fn ram_tier_goes_first_and_biggest_first_under_memory_pressure() {
    let sandbox = HostSandbox::new("pressure");
    aged_tree(
        &sandbox.ram.join("spawn-a-small"),
        &["f"],
        1_024,
        RAM_OLD_SECS,
    );
    aged_tree(
        &sandbox.ram.join("spawn-b-big"),
        &["f"],
        65_536,
        RAM_OLD_SECS,
    );
    aged_tree(
        &sandbox.tmp.join("spawn-gate.abc"),
        &["f"],
        10,
        TMP_OLD_SECS,
    );
    let plan = sandbox.plan();
    let order = |outcome: &super::HostGcOutcome| -> Vec<PathBuf> {
        outcome
            .items
            .iter()
            .map(|item| PathBuf::from(&item.path))
            .collect()
    };
    let small = sandbox.ram.join("spawn-a-small");
    let big = sandbox.ram.join("spawn-b-big");
    let disk = sandbox.tmp.join("spawn-gate.abc");

    let mut facts = HostFacts::read();
    facts.pressure = MemoryPressure::Normal;
    let calm = sweep(&plan, &facts, false);
    assert_eq!(order(&calm), vec![small.clone(), big.clone(), disk.clone()]);
    assert_eq!(calm.memory_pressure, MemoryPressure::Normal);

    facts.pressure = MemoryPressure::High;
    let pressed = sweep(&plan, &facts, false);
    assert_eq!(
        order(&pressed),
        vec![big.clone(), small.clone(), disk.clone()]
    );

    let applied = sweep(&plan, &facts, true);
    assert_eq!(
        order(&applied),
        vec![big.clone(), small.clone(), disk.clone()]
    );
    assert_eq!(applied.memory_pressure, MemoryPressure::High);
    let reclaimed: Vec<_> = applied.items.iter().map(|item| item.decision).collect();
    assert_eq!(
        reclaimed,
        vec![
            GcDecision::Reclaim { bytes: 65_536 },
            GcDecision::Reclaim { bytes: 1_024 },
            GcDecision::Reclaim { bytes: 10 },
        ]
    );
    assert!(!big.exists() && !small.exists() && !disk.exists());
}

#[test]
fn a_mount_inside_keeps_scratch() {
    let sandbox = HostSandbox::new("mount_inside");
    let mounted = sandbox.tmp.join("spawn-mnt");
    aged_tree(&mounted, &["m/f"], 10, TMP_OLD_SECS);
    let mut facts = HostFacts::read();
    facts.mounts = Mounts(Some(vec![(mounted.join("m"), "tmpfs".to_string())]));
    let applied = sweep(&sandbox.plan(), &facts, true);
    let kept = GcDecision::Skip(SkipReason::OutsideAllowedRoot);
    assert_eq!(decision_of(&applied, &mounted), Some(kept));
    assert!(mounted.join("m/f").exists());
}

#[test]
fn mountinfo_tells_ram_backed_roots_and_meminfo_tells_pressure() {
    let mountinfo = "22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw\n\
                     23 22 0:21 / /dev/shm rw,nosuid,nodev shared:2 - tmpfs tmpfs rw\n\
                     24 22 0:22 / /mnt/with\\040space rw shared:3 - ext4 /dev/sdb1 rw\n\
                     25 22 0:23 / /srv/ram rw - ramfs ramfs rw\n";
    let parsed = Mounts::parse(mountinfo);
    assert!(parsed.contains(&(PathBuf::from("/mnt/with space"), "ext4".to_string())));
    let mounts = Mounts(Some(parsed));
    let backed = |path: &str| mounts.ram_backed(&PathBuf::from(path));
    assert_eq!(backed("/dev/shm"), Some(true));
    assert_eq!(backed("/dev/shm/spawn-x"), Some(true));
    assert_eq!(backed("/srv/ram/x"), Some(true));
    assert_eq!(
        backed("/dev/shmx"),
        Some(false),
        "a sibling, not under /dev/shm"
    );
    assert_eq!(backed("/home/x"), Some(false));
    assert_eq!(Mounts(None).ram_backed(&PathBuf::from("/dev/shm")), None);

    let meminfo = |available: u64| format!("MemTotal: 1000 kB\nMemAvailable: {available} kB\n");
    assert_eq!(
        MemoryPressure::of_meminfo(&meminfo(50)),
        MemoryPressure::High
    );
    assert_eq!(
        MemoryPressure::of_meminfo(&meminfo(100)),
        MemoryPressure::Normal
    );
    assert_eq!(
        MemoryPressure::of_meminfo("MemTotal: 1000 kB\n"),
        MemoryPressure::Unknown
    );
    assert_eq!(MemoryPressure::of_meminfo(""), MemoryPressure::Unknown);
}
