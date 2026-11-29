#![cfg(test)]
//! The host sweep's walk and process facts, fail-closed: a descendant
//! another user owns, a directory that cannot be read, `/proc/locks` and
//! `/proc/net/unix` as parsed, a lock `/proc/locks` names, and a `/proc`
//! that cannot show its processes, sockets or locks.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::{
    GcDecision, HostFacts, HostSandbox, Procs, SkipReason, TMP_OLD_SECS, TempDir, aged_tree,
    decision_of, parse_locks, parse_sockets, sweep, sweep_at, walk_footprint, write_file,
};

const KEPT_BY_PID: GcDecision = GcDecision::Skip(SkipReason::ActivePidLock);

#[test]
fn a_descendant_another_user_owns_refuses_the_candidate() {
    let sandbox = HostSandbox::new("foreign_descendant");
    let scratch = sandbox.tmp.join("spawn-mixed");
    aged_tree(&scratch, &["a/b/f", "g"], 10, TMP_OLD_SECS);
    let meta = fs::symlink_metadata(&scratch).expect("stat scratch");
    let own = walk_footprint(&scratch, &meta, meta.uid());
    assert_eq!(own.refused, None, "every entry is its owner's");
    // As a user owning the candidate but none of what is in it.
    let foreign = walk_footprint(&scratch, &meta, meta.uid().wrapping_add(1));
    assert_eq!(foreign.refused, Some(SkipReason::NotOwned));
}

#[test]
fn an_unreadable_directory_inside_keeps_the_candidate() {
    let sandbox = HostSandbox::new("unreadable");
    let scratch = sandbox.tmp.join("spawn-sealed");
    aged_tree(
        &scratch,
        &["open/f", "sealed/inner/session.bin"],
        10,
        TMP_OLD_SECS,
    );
    let sealed = scratch.join("sealed");
    fs::set_permissions(&sealed, fs::Permissions::from_mode(0o000)).expect("seal");
    if fs::read_dir(&sealed).is_ok() {
        // Run as root: nothing is unreadable, so there is nothing to prove.
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o700)).expect("unseal");
        return;
    }
    let applied = sweep(&sandbox.plan(), &HostFacts::read(), true);
    fs::set_permissions(&sealed, fs::Permissions::from_mode(0o700)).expect("unseal");
    let unreadable = Some(GcDecision::Skip(SkipReason::Unreadable));
    assert_eq!(decision_of(&applied, &scratch), unreadable);
    assert!(scratch.join("open/f").exists(), "nothing in it is removed");
    assert!(sealed.join("inner/session.bin").exists());
}

#[test]
fn proc_locks_and_unix_sockets_parse() {
    let locks = "1: POSIX  ADVISORY  WRITE 1234 08:01:131074 0 EOF\n\
                 1: -> FLOCK  ADVISORY  WRITE 99 00:2d:7 0 EOF\n\
                 2: OFDLCK ADVISORY  READ  -1 103:02:42 0 EOF\n\
                 3: LEASE  ACTIVE    READ  12 <none> 0 EOF\n";
    let expected: HashSet<(u64, u64)> = [
        ((0x08 << 8) | 0x01, 131_074),
        (0x2d, 7),
        ((0x103 << 8) | 0x02, 42),
    ]
    .into_iter()
    .collect();
    assert_eq!(parse_locks(locks), expected);
    assert!(parse_locks("").is_empty());

    let table = "Num       RefCount Protocol Flags    Type St Inode Path\n\
                 0000000000000000: 00000002 00000000 00010000 0001 01 12345 /run/a b.sock\n\
                 0000000000000000: 00000002 00000000 00010000 0001 01  6789 @abstract\n\
                 0000000000000000: 00000003 00000000 00000000 0001 03 22222\n";
    assert_eq!(parse_sockets(table), vec![PathBuf::from("/run/a b.sock")]);
}

#[test]
fn a_proc_that_cannot_show_its_sockets_or_locks_keeps_everything() {
    let missing = Procs::from_proc(Path::new("/nonexistent/proc"));
    if cfg!(target_os = "linux") {
        assert!(matches!(missing, Procs::Blind), "no /proc on Linux");
    } else {
        assert!(matches!(missing, Procs::Unseen), "no /proc expected");
    }
    let proc = TempDir::new("host_fake_proc");
    fs::create_dir_all(proc.0.join("self")).expect("fake self");
    symlink("/", proc.0.join("self/cwd")).expect("fake cwd");
    let blind = Procs::from_proc(&proc.0);
    assert!(matches!(blind, Procs::Blind), "no net/unix, no locks");
    let unix = b"Num RefCount Protocol Flags Type St Inode Path\n";
    write_file(&proc.0.join("net/unix"), unix, None);
    let blind = Procs::from_proc(&proc.0);
    assert!(matches!(blind, Procs::Blind), "no locks");

    let sandbox = HostSandbox::new("blind");
    let scratch = sandbox.tmp.join("spawn-old");
    aged_tree(&scratch, &["f"], 10, TMP_OLD_SECS);
    let mut facts = HostFacts::read();
    facts.procs = blind;
    let applied = sweep(&sandbox.plan(), &facts, true);
    assert_eq!(decision_of(&applied, &scratch), Some(KEPT_BY_PID));
    assert!(scratch.join("f").exists());
}

#[test]
fn a_lock_proc_locks_names_keeps_scratch_on_linux() {
    let sandbox = HostSandbox::new("proc_locks");
    let locked = sandbox.tmp.join("spawn-locked");
    let free = sandbox.tmp.join("spawn-free");
    aged_tree(&locked, &["db/data.bin"], 10, TMP_OLD_SECS);
    aged_tree(&free, &["data.bin"], 10, TMP_OLD_SECS);
    let file = fs::metadata(locked.join("db/data.bin")).expect("stat locked file");
    let dev = file.dev();
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & 0xffff_f000);
    let minor = (dev & 0xff) | ((dev >> 12) & 0xffff_ff00);
    let line = format!(
        "1: POSIX  ADVISORY  WRITE 1 {major:02x}:{minor:02x}:{} 0 EOF\n",
        file.ino()
    );
    let proc = TempDir::new("host_lock_proc");
    fs::create_dir_all(proc.0.join("self")).expect("fake self");
    symlink("/", proc.0.join("self/cwd")).expect("fake cwd");
    let unix = b"Num RefCount Protocol Flags Type St Inode Path\n";
    write_file(&proc.0.join("net/unix"), unix, None);
    write_file(&proc.0.join("locks"), line.as_bytes(), None);
    let mut facts = HostFacts::read();
    facts.procs = Procs::from_proc(&proc.0);
    assert!(matches!(facts.procs, Procs::Seen { .. }));
    let later = SystemTime::now() + Duration::from_secs(TMP_OLD_SECS);
    let dry = sweep_at(&sandbox.plan(), &facts, false, later);
    let dry_run = GcDecision::Skip(SkipReason::DryRun);
    let expected = if cfg!(target_os = "linux") {
        KEPT_BY_PID
    } else {
        dry_run
    };
    assert_eq!(decision_of(&dry, &locked), Some(expected), "a locked file");
    assert_eq!(decision_of(&dry, &free), Some(dry_run), "nothing holds it");
}
