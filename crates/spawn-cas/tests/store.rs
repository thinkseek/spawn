//! spawn-cas on disk: the layout shared with `spawn-node`'s Go `cas`
//! package (its `cas_test.go`, case for case), verification, pins, and LRU GC.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, SystemTime};

use spawn_cas::{
    Algo, CAS_MARKER, CHUNK_MAX, CasError, Digest, NS_ARTIFACTS, NS_BACKUP, NS_BASE_CACHE, NS_DATA,
    OnDamage, Quotas, Store, TMP_MAX_AGE, default_quotas, is_valid_name, sha256_of,
};

/// A fresh directory under the temporary directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "spawn-cas-test-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("scratch");
        Self(path)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A clock tests move by hand.
#[derive(Clone)]
struct ManualClock(Arc<Mutex<SystemTime>>);

impl ManualClock {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(
            SystemTime::UNIX_EPOCH + Duration::from_hours(500_000),
        )))
    }

    fn advance(&self, by: Duration) {
        *self.0.lock().expect("clock") += by;
    }

    fn store(&self, root: &Path) -> Store {
        let clock = self.0.clone();
        Store::open(root)
            .expect("open")
            .with_clock(Arc::new(move || *clock.lock().expect("clock")))
    }
}

fn hex_of(byte: &str) -> String {
    byte.repeat(32)
}

#[test]
fn digests_parse_only_prefixed_lowercase_hex() {
    let hex = hex_of("ab");
    let good = format!("sha256:{hex}");
    let digest = Digest::parse(&good).expect(&good);
    assert_eq!(digest.to_string(), good);
    assert_eq!(good.parse::<Digest>().expect("from_str"), digest);
    for bad in [
        hex.clone(),
        format!("sha256:{}", hex.to_uppercase()),
        format!("blake3:{hex}"),
        format!("md5:{hex}"),
        format!("SHA256:{hex}"),
        format!("sha256:{}", &hex[..63]),
        format!("sha256:{hex}0"),
        "sha256:".to_string(),
        format!(":{hex}"),
        format!("sha256:{}zz", &hex[..62]),
        format!("sha256: {}", &hex[..63]),
    ] {
        assert!(
            matches!(Digest::parse(&bad), Err(CasError::BadDigest { .. })),
            "{bad:?} accepted"
        );
    }
    assert_eq!(
        sha256_of(b"abc").to_string(),
        "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn put_lays_out_objects_and_verifies_them() {
    let scratch = Scratch::new("layout");
    let store = Store::open(scratch.join("cas")).expect("open");
    let digest = store.put_bytes(NS_ARTIFACTS, b"hello").expect("put");
    let path = store.object_path(&digest);
    assert_eq!(
        path,
        scratch
            .join("cas")
            .join("objects/sha256")
            .join(&digest.hex()[..2])
            .join(digest.hex())
    );
    let meta = fs::metadata(&path).expect("object");
    assert_eq!(meta.permissions().mode() & 0o777, 0o444);
    assert!(scratch.join("cas").join(CAS_MARKER).is_file());
    for directory in ["objects", "chunk-index", "pins", "access", "tmp"] {
        assert!(scratch.join("cas").join(directory).is_dir(), "{directory}");
    }
    assert!(
        store
            .access_path(NS_ARTIFACTS, &digest)
            .ends_with(format!("access/artifacts/sha256/{}", digest.hex()))
    );
    assert!(store.access_path(NS_ARTIFACTS, &digest).is_file());
    store.verify(&digest).expect("verify");
    assert_eq!(store.read(&digest).expect("read"), b"hello");

    // Bytes that do not hash to the address are refused and removed.
    let other = sha256_of(b"other");
    let refused = store.put(NS_ARTIFACTS, &mut &b"not other"[..], &other);
    assert!(refused.is_err_and(|error| error.is_mismatch()));
    assert!(!store.has(&other), "a mismatching object was stored");
    assert_eq!(fs::read_dir(store.tmp_dir()).expect("tmp").count(), 0);

    // Damage on disk is caught on read; read drops the damaged object.
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");
    fs::write(&path, "HELLO").expect("damage");
    assert!(
        store
            .verify(&digest)
            .is_err_and(|error| error.is_mismatch())
    );
    assert!(store.has(&digest), "verify only reports");
    assert!(store.read(&digest).is_err_and(|error| error.is_mismatch()));
    assert!(!store.has(&digest), "read removed the damaged object");
    assert!(store.read(&digest).is_err_and(|error| error.is_not_found()));
}

#[test]
fn commit_verifies_and_removes_a_mismatching_temporary() {
    let scratch = Scratch::new("commit");
    let store = Store::open(scratch.join("cas")).expect("open");
    let (mut file, staged) = store.temp_file("fetch").expect("temp");
    assert!(staged.starts_with(store.tmp_dir()));
    file.write_all(b"payload").expect("write");
    drop(file);
    let wrong = sha256_of(b"something else");
    assert!(
        store
            .commit(NS_ARTIFACTS, &staged, &wrong)
            .is_err_and(|error| error.is_mismatch())
    );
    assert!(!staged.exists(), "the mismatching temporary was removed");

    let (mut file, staged) = store.temp_file("fetch").expect("temp");
    file.write_all(b"payload").expect("write");
    drop(file);
    let right = sha256_of(b"payload");
    let placed = store.commit(NS_BACKUP, &staged, &right).expect("commit");
    assert_eq!(placed, store.object_path(&right));
    assert!(!staged.exists());
    assert!(store.access_path(NS_BACKUP, &right).is_file());
    // A namespace outside the name rule is refused before anything moves.
    assert!(matches!(
        store.touch("../escape", &right),
        Err(CasError::BadName { .. })
    ));
    assert!(
        store
            .partial_path(&right)
            .ends_with(format!("tmp/sha256-{}.part", right.hex()))
    );
}

#[test]
fn symlinks_and_special_files_are_never_objects() {
    let scratch = Scratch::new("symlink");
    let store = Store::open(scratch.join("cas")).expect("open");
    let digest = sha256_of(b"outside");
    let outside = scratch.join("outside");
    fs::write(&outside, "outside").expect("write");
    let path = store.object_path(&digest);
    fs::create_dir_all(path.parent().expect("shard")).expect("mkdir");
    std::os::unix::fs::symlink(&outside, &path).expect("symlink");
    assert!(!store.has(&digest));
    assert!(matches!(
        store.open_object(&digest),
        Err(CasError::NotPlain(_))
    ));
    assert!(matches!(store.read(&digest), Err(CasError::NotPlain(_))));
    assert!(store.objects(Algo::Sha256).expect("list").is_empty());
    // A symlink staged for a commit is refused (and only the link removed).
    let staged = store.tmp_dir().join("link");
    std::os::unix::fs::symlink(&outside, &staged).expect("symlink");
    assert!(store.commit(NS_ARTIFACTS, &staged, &digest).is_err());
    assert!(fs::symlink_metadata(&staged).is_err());
    assert_eq!(fs::read(&outside).expect("outside"), b"outside");
}

#[test]
fn a_foreign_directory_is_never_a_store() {
    let scratch = Scratch::new("foreign");
    let root = scratch.join("project");
    fs::create_dir_all(&root).expect("mkdir");
    fs::write(root.join("notes.txt"), "mine").expect("write");
    assert!(matches!(Store::open(&root), Err(CasError::NotCas(_))));
    assert!(!root.join(CAS_MARKER).exists());
    assert!(!root.join("objects").exists());
    // An empty directory is claimed, a missing one made.
    fs::create_dir_all(scratch.join("empty")).expect("mkdir");
    Store::open(scratch.join("empty")).expect("empty");
    Store::open(scratch.join("missing/deeper")).expect("missing");
    assert!(scratch.join("missing/deeper").join(CAS_MARKER).is_file());
}

/// An unpin waits on the pin lock, as an addition does: while a hold of
/// that lock is kept here, an unpin on a thread of its own gets no
/// further, and the pin goes the moment the hold ends. So an unpin never
/// lands inside `pin_add`'s read-union-replace, where the replacement
/// would bring the pin back, and no GC pass sees one half-removed.
#[test]
fn unpin_waits_for_the_pin_lock() {
    let scratch = Scratch::new("unpin-lock");
    let store = Arc::new(Store::open(scratch.join("cas")).expect("open"));
    let digest = store.put_bytes(NS_ARTIFACTS, b"pinned").expect("put");
    store
        .pin("context", "task-613", std::slice::from_ref(&digest))
        .expect("pinned");
    let pin = scratch.join("cas/pins/context/task-613");
    assert!(pin.is_file(), "the pin is written");
    let held = store.lock_gc().expect("the pin lock");
    let (tell, told) = std::sync::mpsc::channel();
    let unpinning = {
        let store = Arc::clone(&store);
        std::thread::spawn(move || {
            tell.send(()).expect("the unpin begins");
            store.unpin("context", "task-613").expect("unpinned");
        })
    };
    told.recv().expect("the thread runs");
    std::thread::sleep(Duration::from_millis(250));
    assert!(pin.is_file(), "the pin stays while the lock is held");
    drop(held);
    unpinning.join().expect("the unpin ends");
    assert!(!pin.exists(), "and goes once the lock is free");
    assert!(store.pinned().expect("pinned").is_empty());
}

/// `pin_add` keeps every writer's addition: the pin is read, unioned and
/// replaced under one hold of the pin lock, so eight threads adding a
/// digest each to one pin leave all eight named, and a pin that is not
/// there yet is made by the first of them. A read-then-write of the same
/// shape (`pin`) is what that replaces.
#[test]
fn pin_add_unions_what_every_writer_adds() {
    let scratch = Scratch::new("pin-add");
    let store = Arc::new(Store::open(scratch.join("cas")).expect("open"));
    let digests: Vec<Digest> = (0..8u8)
        .map(|n| {
            store
                .put_bytes(NS_ARTIFACTS, &[n])
                .expect("put one of them")
        })
        .collect();
    // Added at once to a pin nobody wrote yet.
    let threads: Vec<_> = digests
        .iter()
        .cloned()
        .map(|digest| {
            let store = Arc::clone(&store);
            std::thread::spawn(move || {
                store
                    .pin_add("context", "task-612", std::slice::from_ref(&digest))
                    .expect("add one digest");
            })
        })
        .collect();
    for thread in threads {
        thread.join().expect("a writer");
    }
    let pinned = store.pinned().expect("pinned");
    for digest in &digests {
        assert!(pinned.contains(digest), "{digest} survived");
    }
    assert_eq!(pinned.len(), digests.len(), "and nothing else is pinned");
    // Added again: the pin keeps what it had, and names each one once.
    store
        .pin_add("context", "task-612", std::slice::from_ref(&digests[0]))
        .expect("add one again");
    let text = fs::read_to_string(scratch.join("cas/pins/context/task-612")).expect("the pin");
    assert_eq!(text.lines().count(), digests.len(), "{text}");
    assert_eq!(store.pinned().expect("pinned").len(), digests.len());
    // No temporary is left beside it, and the names are checked as
    // `pin`'s are.
    let names: Vec<_> = fs::read_dir(scratch.join("cas/pins/context"))
        .expect("dir")
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(matches!(
        store.pin_add(".hidden", "x", &digests[..1]),
        Err(CasError::BadName { .. })
    ));
    assert!(matches!(
        store.pin_add("x", "a/b", &digests[..1]),
        Err(CasError::BadName { .. })
    ));
}

#[test]
fn pins_are_whole_files_of_prefixed_digests_with_checked_names() {
    let scratch = Scratch::new("pins");
    let store = Store::open(scratch.join("cas")).expect("open");
    let one = store.put_bytes(NS_ARTIFACTS, b"one").expect("put");
    let two = store.put_bytes(NS_BASE_CACHE, b"two").expect("put");
    store
        .pin("lease", "gate-aaaaaaaa.1", &[one.clone(), two.clone()])
        .expect("pin");
    let text = fs::read_to_string(scratch.join("cas/pins/lease/gate-aaaaaaaa.1")).expect("pin");
    assert_eq!(text, format!("{one}\n{two}\n"));
    assert_eq!(
        store.pin_names("lease").expect("names"),
        ["gate-aaaaaaaa.1"]
    );
    assert_eq!(
        store
            .pinned()
            .expect("pinned")
            .into_iter()
            .collect::<Vec<_>>(),
        {
            let mut both = vec![one.clone(), two.clone()];
            both.sort();
            both
        }
    );
    // No temporary is left beside it.
    let names: Vec<_> = fs::read_dir(scratch.join("cas/pins/lease"))
        .expect("dir")
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");
    for bad in [
        "",
        ".hidden",
        "-dash",
        "a/b",
        "..",
        "sp ace",
        &"a".repeat(129),
    ] {
        assert!(!is_valid_name(bad), "{bad:?}");
        assert!(matches!(
            store.pin(bad, "x", std::slice::from_ref(&one)),
            Err(CasError::BadName { .. })
        ));
        assert!(matches!(
            store.pin("x", bad, std::slice::from_ref(&one)),
            Err(CasError::BadName { .. })
        ));
    }
    for good in ["a", "_x", "gate-1.2:3_4", &"a".repeat(128)] {
        assert!(is_valid_name(good), "{good:?}");
    }
    store.unpin("lease", "gate-aaaaaaaa.1").expect("unpin");
    store
        .unpin("lease", "gate-aaaaaaaa.1")
        .expect("unpin twice");
    assert!(store.pinned().expect("pinned").is_empty());
}

/// Go `TestLRUGCKeepsPinned`: pinned objects survive LRU eviction; unpinned
/// old objects go first; a namespace under its quota is left alone.
#[test]
fn lru_gc_keeps_pinned_objects() {
    let scratch = Scratch::new("lru");
    let clock = ManualClock::new();
    let store = clock.store(&scratch.join("cas"));
    let mut digests = Vec::new();
    for at in 0..6_u8 {
        digests.push(
            store
                .put_bytes(NS_ARTIFACTS, &[b'a' + at; 100])
                .expect("put"),
        );
        clock.advance(Duration::from_mins(1));
    }
    let base = store.put_bytes(NS_BASE_CACHE, &[b'z'; 1000]).expect("put");
    // The two oldest are pinned (a live lease, a warm base).
    store
        .pin(
            "lease",
            "gate-aaaaaaaa.1",
            std::slice::from_ref(&digests[0]),
        )
        .expect("pin");
    store
        .pin("warm", &"a".repeat(40), std::slice::from_ref(&digests[1]))
        .expect("pin");
    // Using digests[2] again makes it recent.
    clock.advance(Duration::from_mins(1));
    store.touch(NS_ARTIFACTS, &digests[2]).expect("touch");
    let quotas = Quotas::from([
        (NS_ARTIFACTS.to_string(), 300),
        (NS_BASE_CACHE.to_string(), 5000),
    ]);
    let report = store.gc(&quotas).expect("gc");
    // 600 bytes, quota 300: oldest unpinned first: 3, 4; then 400 left
    // (0, 1 pinned; 2, 5): 5 is older than 2's new use.
    for (at, want) in [true, true, true, false, false, false]
        .into_iter()
        .enumerate()
    {
        assert_eq!(store.has(&digests[at]), want, "digests[{at}]");
        // Object first, record second: neither is left for an evicted one.
        assert_eq!(store.access_path(NS_ARTIFACTS, &digests[at]).exists(), want);
    }
    assert!(store.has(&base));
    assert_eq!(report.namespace_use[NS_ARTIFACTS], 300, "{report:?}");
    assert_eq!(report.namespace_use[NS_BASE_CACHE], 1000, "{report:?}");
    assert!(report.kept_pinned >= 1, "{report:?}");
    assert_eq!(
        report.evicted,
        [digests[3].clone(), digests[4].clone(), digests[5].clone()]
    );
    assert_eq!(report.freed_bytes, 300);
    // Unpinning makes them collectable, in LRU order.
    store.unpin("lease", "gate-aaaaaaaa.1").expect("unpin");
    store.unpin("warm", &"a".repeat(40)).expect("unpin");
    store
        .gc(&Quotas::from([(NS_ARTIFACTS.to_string(), 100)]))
        .expect("gc");
    assert!(!store.has(&digests[0]) && !store.has(&digests[1]) && store.has(&digests[2]));
}

#[test]
fn namespaces_without_a_quota_are_never_evicted_and_quotas_are_configurable() {
    let scratch = Scratch::new("quotas");
    let store = Store::open(scratch.join("cas")).expect("open");
    let quotas = default_quotas();
    assert_eq!(quotas[NS_ARTIFACTS], 20 << 30);
    assert_eq!(quotas[NS_BASE_CACHE], 50 << 30);
    assert!(!quotas.contains_key(NS_BACKUP) && !quotas.contains_key(NS_DATA));
    let backup = store.put_bytes(NS_BACKUP, &[1; 64]).expect("put");
    let data = store.put_bytes(NS_DATA, &[2; 64]).expect("put");
    let mut tight = Quotas::from([
        (NS_ARTIFACTS.to_string(), 0),
        (NS_BASE_CACHE.to_string(), 0),
    ]);
    let report = store.gc(&tight).expect("gc");
    assert!(store.has(&backup) && store.has(&data), "{report:?}");
    assert_eq!(report.namespace_use[NS_BACKUP], 64);
    tight.insert(NS_DATA.to_string(), 0);
    store.gc(&tight).expect("gc");
    assert!(store.has(&backup) && !store.has(&data));
}

/// Go `TestGCCrashOnly`: an access record whose object is gone, and a torn
/// pin file, leave a store the next pass reads correctly.
#[test]
fn gc_is_crash_only() {
    let scratch = Scratch::new("crash");
    let store = Store::open(scratch.join("cas")).expect("open");
    let digest = store.put_bytes(NS_ARTIFACTS, b"x").expect("put");
    fs::remove_file(store.object_path(&digest)).expect("remove"); // a crash between the two
    fs::write(scratch.join("cas/pins/torn"), "sha256:abc\nnot a digest").expect("torn");
    store.gc(&default_quotas()).expect("gc");
    assert!(
        !store.access_path(NS_ARTIFACTS, &digest).exists(),
        "dangling access record kept"
    );
    // The whole store removed mid-life: the next open needs no repair.
    fs::remove_dir_all(scratch.join("cas/objects")).expect("rm");
    fs::remove_dir_all(scratch.join("cas/access")).expect("rm");
    let store = Store::open(scratch.join("cas")).expect("reopen");
    store.put_bytes(NS_ARTIFACTS, b"again").expect("put");
}

#[test]
fn gc_purges_stale_temporaries_by_the_store_clock() {
    let scratch = Scratch::new("tmp");
    let clock = ManualClock::new();
    // The files' mtimes are real; the store's clock starts at the present.
    *clock.0.lock().expect("clock") = SystemTime::now();
    let store = clock.store(&scratch.join("cas"));
    let (_, fresh) = store.temp_file("put").expect("temp");
    fs::create_dir_all(store.tmp_dir().join("unpacked/inner")).expect("mkdir");
    let digest = sha256_of(b"held");
    store
        .pin("owner", "name", std::slice::from_ref(&digest))
        .expect("pin");
    fs::write(scratch.join("cas/pins/owner/.pin-1-1"), "torn").expect("torn temp");
    assert_eq!(store.gc(&default_quotas()).expect("gc").stale_tmp, 0);
    assert!(fresh.exists());
    clock.advance(TMP_MAX_AGE + Duration::from_mins(1));
    let report = store.gc(&default_quotas()).expect("gc");
    assert_eq!(report.stale_tmp, 3, "{report:?}");
    assert_eq!(fs::read_dir(store.tmp_dir()).expect("tmp").count(), 0);
    assert!(!scratch.join("cas/pins/owner/.pin-1-1").exists());
    assert!(
        scratch.join("cas/pins/owner/name").exists(),
        "a pin is no temporary"
    );
}

/// Namespace membership: the namespaces holding an access record of an
/// object, and removing the object file alone leaves every record.
#[test]
fn namespaces_of_lists_access_records_and_remove_object_file_keeps_them() {
    let scratch = Scratch::new("namespaces");
    let store = Store::open(scratch.join("cas")).expect("open");
    let digest = store.put_bytes(NS_DATA, b"snapshot").expect("put");
    store.touch(NS_BACKUP, &digest).expect("touch");
    assert_eq!(
        store.namespaces_of(&digest).expect("namespaces"),
        [NS_BACKUP, NS_DATA]
    );
    let unknown = sha256_of(b"nobody");
    assert!(store.namespaces_of(&unknown).expect("none").is_empty());
    assert!(store.remove_object_file(&digest).expect("remove"));
    assert!(!store.has(&digest));
    assert!(store.access_path(NS_DATA, &digest).exists());
    assert!(store.access_path(NS_BACKUP, &digest).exists());
}

#[test]
fn remove_object_and_listing_take_only_well_formed_objects() {
    let scratch = Scratch::new("list");
    let store = Store::open(scratch.join("cas")).expect("open");
    let digest = store.put_bytes(NS_ARTIFACTS, b"listed").expect("put");
    store.touch(NS_BASE_CACHE, &digest).expect("touch");
    let shard = scratch.join("cas/objects/sha256").join(&digest.hex()[..2]);
    fs::write(shard.join("notes.jsonl"), "x").expect("write");
    fs::create_dir_all(scratch.join("cas/objects/sha256/zz")).expect("mkdir");
    let listed = store.objects(Algo::Sha256).expect("list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].digest, digest);
    assert!(store.remove_object(&digest).expect("remove"));
    assert!(!store.remove_object(&digest).expect("remove twice"));
    assert!(!store.access_path(NS_ARTIFACTS, &digest).exists());
    assert!(!store.access_path(NS_BASE_CACHE, &digest).exists());
    assert!(shard.join("notes.jsonl").exists());
}

/// PR#399 R3 F1d: `Store::put_or_repair_bytes` closes the corrupt-chunk
/// dedup hole. A first write stores (`stored=true`); a healthy re-PUT is a
/// clean dedup (`stored=false`); a corrupt read-only (0444) object is
/// atomically staged + renamed over and repaired (`stored=true`, exact
/// bytes, verifies); a further PUT dedups again.
#[test]
fn put_or_repair_bytes_dedups_clean_and_repairs_corrupt_readonly() {
    let scratch = Scratch::new("r3-repair-bytes");
    let store = Store::open(scratch.join("cas")).expect("open");
    let payload = b"r3-put-or-repair-bytes-payload".to_vec();
    let digest = sha256_of(&payload);

    let (d1, stored_first) = store
        .put_or_repair_bytes(NS_DATA, &payload)
        .expect("first put_or_repair");
    assert_eq!(d1, digest);
    assert!(stored_first, "a new object must be reported stored=true");
    assert_eq!(store.read(&digest).expect("read back"), payload);

    // Healthy existing object: clean content-addressed dedup, no rewrite.
    let (d2, stored_dedup) = store
        .put_or_repair_bytes(NS_DATA, &payload)
        .expect("healthy dedup put");
    assert_eq!(d2, digest);
    assert!(
        !stored_dedup,
        "a verifying existing object must report stored=false"
    );

    // Corrupt the physical object and restore the production 0444 mode so
    // the repair must rename over a read-only inode in a writable shard dir.
    let path = store.object_path(&digest);
    let mut perms = fs::metadata(&path).expect("meta").permissions();
    perms.set_mode(0o644);
    fs::set_permissions(&path, perms).expect("chmod writable");
    let mut bad = fs::read(&path).expect("read corrupt target");
    assert_eq!(bad.len(), payload.len());
    bad[0] ^= 0xFF;
    fs::write(&path, &bad).expect("write corruption");
    let mut perms = fs::metadata(&path).expect("meta").permissions();
    perms.set_mode(0o444);
    fs::set_permissions(&path, perms).expect("restore 0444");
    assert!(
        store.verify(&digest).is_err(),
        "corrupt object must fail verify"
    );

    let (d3, stored_repair) = store
        .put_or_repair_bytes(NS_DATA, &payload)
        .expect("repair put_or_repair");
    assert_eq!(d3, digest);
    assert!(
        stored_repair,
        "a corrupt/missing object must be atomically repaired with stored=true"
    );
    assert_eq!(store.read(&digest).expect("repaired read"), payload);
    store.verify(&digest).expect("repaired object verifies");

    // The repaired inode is healthy: the next identical PUT is a dedup.
    let (_, stored_after) = store
        .put_or_repair_bytes(NS_DATA, &payload)
        .expect("post-repair dedup");
    assert!(!stored_after, "the repaired object must dedup on re-PUT");
}

/// PR#399 R5 P1-1: `put_or_repair_bytes`'s damage probe is length-bounded at
/// the incoming payload. An on-disk corrupt file grown to ~1 MiB beyond the
/// incoming bytes must be rejected by the bounded probe as `TooLarge` (never
/// read unbounded into memory) and then repaired atomically with the exact
/// payload and `stored=true`.
#[test]
fn put_or_repair_bytes_repairs_oversized_corrupt_file_via_bounded_probe() {
    let scratch = Scratch::new("r5-oversized-repair");
    let store = Store::open(scratch.join("cas")).expect("open");
    let payload = b"r5-oversized-bounded-probe-payload".to_vec();
    let digest = sha256_of(&payload);

    let (d1, stored_first) = store
        .put_or_repair_bytes(NS_DATA, &payload)
        .expect("first put_or_repair");
    assert_eq!(d1, digest);
    assert!(stored_first);

    // Grow the physical object far beyond the incoming length (the original
    // prefix stays, extended with zero bytes), and make it writable so the
    // growth is possible. The resulting bytes no longer hash to `digest`.
    let path = store.object_path(&digest);
    let mut perms = fs::metadata(&path).expect("meta").permissions();
    perms.set_mode(0o644);
    fs::set_permissions(&path, perms).expect("chmod writable");
    let grow = fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open corrupt target for growth");
    grow.set_len(payload.len() as u64 + 1_048_576)
        .expect("grow corrupt file ~1 MiB past incoming");
    drop(grow);
    let grown_len = fs::metadata(&path).expect("grown meta").len();
    assert!(grown_len > payload.len() as u64 + 1_048_575);

    // The bounded probe at the incoming length fails fast with TooLarge
    // instead of materializing the oversized file.
    let probe = store.read_with_bounded(&digest, OnDamage::Keep, payload.len() as u64);
    assert!(
        matches!(probe, Err(CasError::TooLarge { .. })),
        "oversized corrupt target must trip the length cap, got {probe:?}"
    );

    // The repair path treats the failed probe as "not a healthy duplicate"
    // and installs the exact incoming payload.
    let (d2, stored_repair) = store
        .put_or_repair_bytes(NS_DATA, &payload)
        .expect("oversized corrupt repair");
    assert_eq!(d2, digest);
    assert!(
        stored_repair,
        "oversized corrupt object must be repaired stored=true"
    );
    let repaired = store.read(&digest).expect("repaired read");
    assert_eq!(repaired, payload);
    store.verify(&digest).expect("repaired object verifies");
    assert_eq!(
        fs::metadata(&path).expect("repaired meta").len(),
        payload.len() as u64,
        "the rename install must replace the giant inode with the exact payload"
    );
    let mode = fs::metadata(&path).expect("mode meta").permissions().mode() & 0o777;
    assert_eq!(mode, 0o444, "repaired object is production read-only mode");

    // The next identical PUT is a clean bounded dedup.
    let (_, stored_dedup) = store
        .put_or_repair_bytes(NS_DATA, &payload)
        .expect("post-repair dedup");
    assert!(!stored_dedup);
}

/// Deterministic rendezvous proving a contender thread has reached
/// `Store::lock_object_repair()`'s blocking `flock` on `<cas>/.repair.lock`.
///
/// The previous instrument polled the GLOBAL `/proc/locks` for a `->` waiter
/// line matched by raw `(st_dev, ino)`. That view is not a reliable test
/// oracle under the gate's bubblewrap shape (`--unshare-pid --proc /proc`):
/// the fresh procfs/PID namespace can filter the lock list until it reads
/// empty even while a lock is genuinely held, and the device token is
/// filesystem-dependent (btrfs/tmpfs anonymous devices report `major 0`,
/// e.g. raw `st_dev=37` decodes to `0:37`). The rendezvous below is
/// process-local and path-exact: it inspects this process's own task syscall
/// entries (the same mechanism the two-waiter `publish` race already uses),
/// so it is independent of the global `/proc/locks` view and of the backing
/// filesystem's device encoding.
#[cfg(target_os = "linux")]
fn wait_for_repair_lock_rendezvous(lock_path: &Path, timeout: Duration) {
    wait_for_repair_lock_syscall_waiters(lock_path, timeout, 1);
}

/// Non-Linux fallback for the rendezvous. The gate and CI run Linux; on other
/// Unix hosts the channel block/release assertions at every call site still
/// pin the serialization property, and this only gives the contender a bounded
/// settle window before those observations.
#[cfg(not(target_os = "linux"))]
fn wait_for_repair_lock_rendezvous(lock_path: &Path, timeout: Duration) {
    let _ = (lock_path, timeout);
    std::thread::sleep(Duration::from_millis(250));
}

/// After the rendezvous confirms the contender is parked in the repair
/// flock, its completion channel must stay silent for `grace`: a thread
/// blocked on the lock cannot finish while the test thread still holds it.
/// A contender that never blocked (genuinely broken product locking) either
/// fails the rendezvous first or trips this assertion.
fn assert_repair_contender_still_blocked(done: &mpsc::Receiver<()>, grace: Duration) {
    match done.recv_timeout(grace) {
        Err(mpsc::RecvTimeoutError::Timeout) => {}
        Ok(()) => {
            panic!("repair-lock contender completed while the test still held the repair lock")
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!(
            "repair-lock contender's completion channel disconnected before release \
             (the contender thread panicked?)"
        ),
    }
}

/// After the test releases the holder lock, the parked contender must finish
/// promptly; the bound turns a product deadlock into a bounded test failure
/// instead of hanging the whole test binary.
fn assert_repair_contender_completed(done: &mpsc::Receiver<()>, bound: Duration) {
    done.recv_timeout(bound)
        .expect("repair-lock contender completed within the bound after the lock was released");
}

#[cfg(target_os = "linux")]
/// `/proc/locks` prints only one waiter for several threads in this process
/// parked on the same flock. Count blocked `flock` syscalls through each
/// task's procfs entry instead, so the race test can rendezvous both the
/// stale reader and the hard-link publisher before releasing the lock.
fn repair_lock_syscall_waiter_count(lock_path: &Path) -> usize {
    let Ok(tasks) = fs::read_dir("/proc/self/task") else {
        return 0;
    };
    let flock_number = libc::SYS_flock.to_string();
    tasks
        .flatten()
        .filter(|entry| {
            let task = entry.path();
            let Ok(syscall) = fs::read_to_string(task.join("syscall")) else {
                return false;
            };
            let mut fields = syscall.split_whitespace();
            if fields.next() != Some(flock_number.as_str()) {
                return false;
            }
            let Some(fd) = fields
                .next()
                .and_then(|value| u64::from_str_radix(value.strip_prefix("0x")?, 16).ok())
            else {
                return false;
            };
            let Ok(target) = fs::read_link(task.join("fd").join(fd.to_string())) else {
                return false;
            };
            target == lock_path
        })
        .count()
}

#[cfg(target_os = "linux")]
fn wait_for_repair_lock_syscall_waiters(lock_path: &Path, timeout: Duration, minimum: usize) {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let observed = repair_lock_syscall_waiter_count(lock_path);
        if observed >= minimum {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {minimum} blocked flock syscall(s) on {}; observed={observed}",
            lock_path.display()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// PR#399 R5 P1-2: the damage-removal path must unlink only the exact inode
/// it read. Deterministic race: the test holds `<cas>/.repair.lock` and parks
/// a `read_with(D, OnDamage::Remove)` reader inside the repair-lock acquire
/// (rendezvous observed through the process-local `/proc/self/task` flock
/// syscall oracle). While the reader is parked — after it opened and hashed
/// the OLD corrupt inode and captured its `(dev, ino)` — the test atomically
/// renames a verified replacement over the object path (the repair-winner
/// install). Releasing the test lock lets the reader run its identity guard:
/// the replacement inode differs, so the reader must NOT unlink it; the
/// original Mismatch error is returned and the replacement reads back exactly.
#[test]
fn read_with_remove_identity_guard_keeps_racing_repair_replacement() {
    let scratch = Scratch::new("r5-inode-guard-race");
    let store = Arc::new(Store::open(scratch.join("cas")).expect("open cas"));
    let original = b"r5-race-original-corrupt-payload".to_vec();
    let digest = sha256_of(&original);

    // Install the object once, then corrupt its bytes in place (same length,
    // one flipped byte) so the reader reaches the hash-mismatch Remove arm.
    let (_, stored) = store
        .put_or_repair_bytes(NS_DATA, &original)
        .expect("initial install");
    assert!(stored);
    let object_path = store.object_path(&digest);
    let mut perms = fs::metadata(&object_path).expect("meta").permissions();
    perms.set_mode(0o644);
    fs::set_permissions(&object_path, perms).expect("chmod corrupt target writable");
    let mut corrupt = fs::read(&object_path).expect("read object to corrupt");
    assert_eq!(corrupt.len(), original.len());
    corrupt[0] ^= 0xFF;
    fs::write(&object_path, &corrupt).expect("write corrupt bytes");
    let old_identity = {
        let meta = fs::symlink_metadata(&object_path).expect("old inode meta");
        (meta.dev(), meta.ino())
    };

    // Hold the exclusive repair lock from the test thread, exactly as a
    // repair critical section would. The lock file is the one the Store's
    // `lock_object_repair` opens.
    let lock_path = store.object_repair_lock_path();
    let test_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .expect("open test repair lock");
    test_lock.lock().expect("test holds exclusive repair lock");

    // Spawn the stale Remove reader. It opens/hashes the corrupt old inode,
    // then blocks in `lock_object_repair`'s flock behind the test lock.
    let reader_store = Arc::clone(&store);
    let reader_digest = digest.clone();
    let (reader_done_tx, reader_done_rx) = mpsc::channel::<()>();
    let reader = std::thread::spawn(move || {
        let outcome = reader_store.read_with(&reader_digest, OnDamage::Remove);
        let _ = reader_done_tx.send(());
        outcome
    });

    wait_for_repair_lock_rendezvous(&lock_path, Duration::from_secs(15));
    assert_repair_contender_still_blocked(&reader_done_rx, Duration::from_millis(250));

    // The reader is parked after capturing the OLD object identity. Perform
    // the repair-winner atomic install: stage the verified payload and
    // rename it over the path, producing a brand-new inode.
    // The repair winner reinstalls the exact verified bytes addressed by
    // `digest` (the healthy counterpart of the corrupted inode the reader
    // opened), staged through the same temp-file + rename install as
    // `Store::put_or_repair_bytes`.
    let replacement = original.clone();
    let (mut staged_file, staged_path) = store.temp_file("r5-race-repair").expect("stage");
    staged_file
        .write_all(&replacement)
        .and_then(|()| staged_file.flush())
        .and_then(|()| staged_file.sync_all())
        .and_then(|()| staged_file.set_permissions(fs::Permissions::from_mode(0o444)))
        .expect("write staged replacement");
    drop(staged_file);
    fs::rename(&staged_path, &object_path).expect("racing repair rename");
    if let Some(parent) = object_path.parent() {
        let dir = fs::File::open(parent).expect("open object dir");
        dir.sync_all().expect("fsync object dir");
    }
    let new_identity = {
        let meta = fs::symlink_metadata(&object_path).expect("new inode meta");
        (meta.dev(), meta.ino())
    };
    assert_ne!(
        old_identity, new_identity,
        "the rename must install a distinct replacement inode"
    );

    // Release the test lock: the parked reader acquires it and runs the
    // identity-guarded removal. It must return the original Mismatch.
    drop(test_lock);
    assert_repair_contender_completed(&reader_done_rx, Duration::from_secs(20));
    let reader_result = reader.join().expect("reader thread joined");
    assert!(
        matches!(reader_result, Err(CasError::Mismatch { .. })),
        "stale reader must report the original hash mismatch, got {reader_result:?}"
    );

    // The racing replacement survived the reader's Remove arm and reads back
    // exactly; the old corrupt inode is the one that is gone (unlinked by the
    // rename semantics — the path now names the healthy replacement).
    let after = store.read(&digest).expect("replacement survives and reads");
    assert_eq!(after, replacement);
    store.verify(&digest).expect("replacement verifies");
    let final_identity = {
        let meta = fs::symlink_metadata(&object_path).expect("final meta");
        (meta.dev(), meta.ino())
    };
    assert_eq!(
        final_identity, new_identity,
        "guard must not unlink the replacement inode"
    );
}

/// PR#399 R6 P1-1: `Store::commit`'s staged-verify + atomic rename install
/// must take the same `.repair.lock` that serializes damage removal and
/// `put_or_repair_bytes`'s repair install. Deterministic race: the test
/// thread holds the exclusive repair lock; a `commit` thread verifies its
/// staged bytes and then parks in the repair flock (rendezvous observed via
/// the process-local `/proc/self/task` flock-syscall oracle); releasing the
/// test lock lets the commit rename the staged object into place and read it
/// back verified.
#[test]
fn commit_serializes_behind_repair_lock() {
    let scratch = Scratch::new("r6-1-commit-repair-lock");
    let store = Arc::new(Store::open(scratch.join("cas")).expect("open cas"));
    let payload = b"r6-1-commit-lock-race-payload".to_vec();
    let digest = sha256_of(&payload);

    let (mut staged_file, staged_path) = store
        .temp_file("r6-1-commit-stage")
        .expect("stage staged payload");
    staged_file
        .write_all(&payload)
        .and_then(|()| staged_file.flush())
        .expect("write staged payload");
    drop(staged_file);

    // Hold the exclusive repair lock from the test thread, exactly as a
    // repair critical section would.
    let lock_path = store.object_repair_lock_path();
    let test_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .expect("open test repair lock");
    test_lock.lock().expect("test holds exclusive repair lock");

    let commit_store = Arc::clone(&store);
    let commit_path = staged_path.clone();
    let commit_digest = digest.clone();
    let (commit_done_tx, commit_done_rx) = mpsc::channel::<()>();
    let committer = std::thread::spawn(move || {
        let outcome = commit_store.commit(NS_DATA, &commit_path, &commit_digest);
        let _ = commit_done_tx.send(());
        outcome
    });

    wait_for_repair_lock_rendezvous(&lock_path, Duration::from_secs(15));
    assert_repair_contender_still_blocked(&commit_done_rx, Duration::from_millis(250));

    // The committer verified the staged bytes and is parked before the
    // rename; the staged file is still present in `tmp/`.
    assert!(
        staged_path.exists(),
        "staged file must remain in place while the commit waits for the repair lock"
    );

    drop(test_lock);
    assert_repair_contender_completed(&commit_done_rx, Duration::from_secs(20));
    let commit_outcome = committer.join().expect("committer thread joined");
    let target = commit_outcome.expect("commit installs after the repair lock is released");
    assert_eq!(target, store.object_path(&digest));
    assert!(
        !staged_path.exists(),
        "staged path is renamed into the object store"
    );
    let got = store.read(&digest).expect("committed object reads back");
    assert_eq!(got, payload);
    store.verify(&digest).expect("committed object verifies");
}

/// PR#399 R6 P1-2: the bounded reader must keep its opened `File` alive
/// through the repair-lock acquire and the inode identity guard. The old
/// `file.take(max_len + 1).read_to_end(..)` moved the `File` into the
/// `Take` wrapper and closed the fd at the end of the read statement, so
/// while the reader was parked on the repair flock no fd pinned the old
/// inode. This test (a) proves via the process-wide `/proc/self/fd` table
/// that the parked bounded reader still holds an fd on the exact old object
/// inode, and (b) runs the same rename-replacement race as the unbounded R5
/// test: the identity guard must spare the replacement and the original
/// Mismatch must surface.
#[test]
fn read_with_bounded_fd_liveness_and_rename_race() {
    let scratch = Scratch::new("r6-2-bounded-fd-race");
    let store = Arc::new(Store::open(scratch.join("cas")).expect("open cas"));
    let original = b"r6-2-bounded-fd-race-original-corrupt-payload".to_vec();
    let digest = sha256_of(&original);

    // Install the object once, then corrupt its bytes in place (same length,
    // one flipped byte) so the bounded reader reaches the hash-mismatch
    // Remove arm.
    let (_, stored) = store
        .put_or_repair_bytes(NS_DATA, &original)
        .expect("initial install");
    assert!(stored);
    let object_path = store.object_path(&digest);
    let mut perms = fs::metadata(&object_path).expect("meta").permissions();
    perms.set_mode(0o644);
    fs::set_permissions(&object_path, perms).expect("chmod corrupt target writable");
    let mut corrupt = fs::read(&object_path).expect("read object to corrupt");
    assert_eq!(corrupt.len(), original.len());
    corrupt[0] ^= 0xFF;
    fs::write(&object_path, &corrupt).expect("write corrupt bytes");
    let old_identity = {
        let meta = fs::symlink_metadata(&object_path).expect("old inode meta");
        (meta.dev(), meta.ino())
    };
    // Bound comfortably above the (corrupt) file length so the size gates
    // pass and the capped read consumes the whole file.
    let max_len = u64::try_from(original.len()).unwrap_or(u64::MAX) + 1;

    // Hold the exclusive repair lock so the reader parks in
    // `lock_object_repair()` after opening/reading/hashing the old inode.
    let lock_path = store.object_repair_lock_path();
    let test_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .expect("open test repair lock");
    test_lock.lock().expect("test holds exclusive repair lock");

    let reader_store = Arc::clone(&store);
    let reader_digest = digest.clone();
    let (reader_done_tx, reader_done_rx) = mpsc::channel::<()>();
    let reader = std::thread::spawn(move || {
        let outcome = reader_store.read_with_bounded(&reader_digest, OnDamage::Remove, max_len);
        let _ = reader_done_tx.send(());
        outcome
    });

    wait_for_repair_lock_rendezvous(&lock_path, Duration::from_secs(15));
    assert_repair_contender_still_blocked(&reader_done_rx, Duration::from_millis(250));

    // FD-liveness assertion: the parked reader must still have an open fd
    // whose underlying inode is the corrupt old object inode. `/proc/self/fd`
    // is the process-wide fd table shared by every thread; `metadata` on the
    // magic symlink stats the file description's underlying inode.
    let mut pinned_old_inode = false;
    let fd_entries = fs::read_dir("/proc/self/fd").expect("read /proc/self/fd");
    for entry in fd_entries.flatten() {
        if let Ok(meta) = fs::metadata(entry.path())
            && (meta.dev(), meta.ino()) == old_identity
        {
            pinned_old_inode = true;
            break;
        }
    }
    assert!(
        pinned_old_inode,
        "bounded reader must keep the old object fd open while parked on the repair lock"
    );

    // Perform the repair-winner atomic install over the corrupt path.
    let replacement = original.clone();
    let (mut staged_file, staged_path) = store
        .temp_file("r6-2-race-repair")
        .expect("stage racing replacement");
    staged_file
        .write_all(&replacement)
        .and_then(|()| staged_file.flush())
        .and_then(|()| staged_file.sync_all())
        .and_then(|()| staged_file.set_permissions(fs::Permissions::from_mode(0o444)))
        .expect("write staged replacement");
    drop(staged_file);
    fs::rename(&staged_path, &object_path).expect("racing repair rename");
    if let Some(parent) = object_path.parent() {
        let dir = fs::File::open(parent).expect("open object dir");
        dir.sync_all().expect("fsync object dir");
    }
    let new_identity = {
        let meta = fs::symlink_metadata(&object_path).expect("new inode meta");
        (meta.dev(), meta.ino())
    };
    assert_ne!(
        old_identity, new_identity,
        "the rename must install a distinct replacement inode"
    );

    // Release the test lock: the parked bounded reader acquires it and runs
    // the identity guard against the NEW inode, so it must not unlink the
    // replacement and must return the original Mismatch.
    drop(test_lock);
    assert_repair_contender_completed(&reader_done_rx, Duration::from_secs(20));
    let reader_result = reader.join().expect("reader thread joined");
    assert!(
        matches!(reader_result, Err(CasError::Mismatch { .. })),
        "bounded stale reader must report the original hash mismatch, got {reader_result:?}"
    );

    let after = store.read(&digest).expect("replacement survives and reads");
    assert_eq!(after, replacement);
    store.verify(&digest).expect("replacement verifies");
    let final_identity = {
        let meta = fs::symlink_metadata(&object_path).expect("final meta");
        (meta.dev(), meta.ino())
    };
    assert_eq!(
        final_identity, new_identity,
        "guard must not unlink the replacement inode"
    );
}

#[test]
fn stream_blob_repairs_sparse_256_mib_oversized_whole_object() {
    let scratch = Scratch::new("r8-sparse-whole");
    let store = Store::open(scratch.join("cas")).expect("open cas");
    let payload = b"r8 sparse whole-object prefix".to_vec();
    let digest = sha256_of(&payload);
    store
        .put_or_repair_bytes(NS_DATA, &payload)
        .expect("initial install");
    let path = store.object_path(&digest);

    let mut permissions = fs::metadata(&path).expect("object metadata").permissions();
    permissions.set_mode(0o644);
    fs::set_permissions(&path, permissions).expect("make object writable");
    let file = fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .expect("open sparse whole object");
    file.set_len(256 * 1024 * 1024)
        .expect("extend whole object to 256 MiB");
    drop(file);
    assert_eq!(
        fs::metadata(&path).expect("sparse metadata").len(),
        256 * 1024 * 1024
    );

    let error = store
        .stream_blob(&digest, &mut io::sink())
        .expect_err("sparse zero-extended object cannot match its digest");
    assert!(
        matches!(error, CasError::Mismatch { .. }),
        "constant-memory verification must reach the hash mismatch, got {error:?}"
    );
    assert!(
        !path.exists(),
        "the mismatching oversized object must be removed by inode identity"
    );

    let (_, stored) = store
        .put_or_repair_bytes(NS_DATA, &payload)
        .expect("repair after streaming mismatch");
    assert!(stored, "repair must install the original small object");
    assert_eq!(store.read(&digest).expect("repaired object"), payload);
    assert_eq!(
        fs::metadata(&path).expect("repaired size").len(),
        payload.len() as u64
    );
}

#[test]
fn stream_blob_identity_guard_keeps_racing_oversized_replacement() {
    let scratch = Scratch::new("r8-stream-inode-race");
    let store = Arc::new(Store::open(scratch.join("cas")).expect("open cas"));
    let original = vec![0x6d; CHUNK_MAX + 4097];
    let digest = sha256_of(&original);
    store
        .put_or_repair_bytes(NS_DATA, &original)
        .expect("initial install");
    let object_path = store.object_path(&digest);

    let mut permissions = fs::metadata(&object_path)
        .expect("object metadata")
        .permissions();
    permissions.set_mode(0o644);
    fs::set_permissions(&object_path, permissions).expect("make object writable");
    let mut damaged = original.clone();
    damaged[0] ^= 0xff;
    fs::write(&object_path, &damaged).expect("corrupt oversized object in place");
    let old_identity = {
        let meta = fs::symlink_metadata(&object_path).expect("old inode meta");
        (meta.dev(), meta.ino())
    };

    let lock_path = store.object_repair_lock_path();
    let test_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .expect("open test repair lock");
    test_lock.lock().expect("test holds exclusive repair lock");

    let reader_store = Arc::clone(&store);
    let reader_digest = digest.clone();
    let (reader_done_tx, reader_done_rx) = mpsc::channel::<()>();
    let reader = std::thread::spawn(move || {
        let outcome = reader_store.stream_blob(&reader_digest, &mut io::sink());
        let _ = reader_done_tx.send(());
        outcome
    });
    wait_for_repair_lock_rendezvous(&lock_path, Duration::from_secs(15));
    assert_repair_contender_still_blocked(&reader_done_rx, Duration::from_millis(250));

    let replacement = original.clone();
    let (mut staged_file, staged_path) = store
        .temp_file("r8-stream-race-repair")
        .expect("stage replacement");
    staged_file
        .write_all(&replacement)
        .and_then(|()| staged_file.flush())
        .and_then(|()| staged_file.sync_all())
        .and_then(|()| staged_file.set_permissions(fs::Permissions::from_mode(0o444)))
        .expect("write staged replacement");
    drop(staged_file);
    fs::rename(&staged_path, &object_path).expect("racing repair rename");
    if let Some(parent) = object_path.parent() {
        fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .expect("fsync object shard");
    }
    let new_identity = {
        let meta = fs::symlink_metadata(&object_path).expect("new inode meta");
        (meta.dev(), meta.ino())
    };
    assert_ne!(old_identity, new_identity);

    drop(test_lock);
    assert_repair_contender_completed(&reader_done_rx, Duration::from_secs(20));
    let result = reader.join().expect("reader thread joined");
    assert!(
        matches!(result, Err(CasError::Mismatch { .. })),
        "stale stream must report its original mismatch, got {result:?}"
    );
    let copied = store
        .stream_blob(&digest, &mut io::sink())
        .expect("valid oversized replacement streams");
    assert_eq!(copied, replacement.len() as u64);
    let final_identity = {
        let meta = fs::symlink_metadata(&object_path).expect("final inode meta");
        (meta.dev(), meta.ino())
    };
    assert_eq!(final_identity, new_identity, "replacement must survive");
}

#[cfg(target_os = "linux")]
fn stage_verified_publish(
    store: &Store,
    payload: &[u8],
) -> (PathBuf, fs::File, spawn_cas::Verified) {
    let (mut file, path) = store.temp_file("r9-publish").expect("stage publish file");
    file.write_all(payload).expect("write publish payload");
    file.flush().expect("flush publish payload");
    drop(file);
    let mut verify = fs::File::open(&path).expect("open staged publish for verification");
    let verified = spawn_cas::verify_reader(&mut verify, &sha256_of(payload))
        .expect("verify staged publish payload");
    (path, verify, verified)
}

#[cfg(target_os = "linux")]
#[test]
fn publish_serializes_with_stale_remove() {
    let scratch = Scratch::new("r10-publish");
    let store = Arc::new(Store::open(scratch.join("cas")).expect("open cas"));
    let payload = "r10 publish hardlink replacement".as_bytes().to_vec();
    let digest = sha256_of(&payload);
    store
        .put_or_repair_bytes(NS_DATA, &payload)
        .expect("install original object");
    let object_path = store.object_path(&digest);
    let mut permissions = fs::metadata(&object_path)
        .expect("object metadata")
        .permissions();
    permissions.set_mode(0o644);
    fs::set_permissions(&object_path, permissions).expect("make object writable");
    let mut damaged = payload.clone();
    damaged[0] ^= 0xff;
    fs::write(&object_path, &damaged).expect("corrupt old object in place");
    let old_identity = {
        let meta = fs::symlink_metadata(&object_path).expect("old inode");
        (meta.dev(), meta.ino())
    };

    let lock_path = store.object_repair_lock_path();
    let test_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open test repair lock");
    test_lock.lock().expect("hold test repair lock");

    // One completion signal per contender on a shared channel; the channel
    // assertions prove neither finishes while the holder lock is held and
    // both finish promptly after release.
    let (contender_done_tx, contender_done_rx) = mpsc::channel::<()>();

    let reader_store = Arc::clone(&store);
    let reader_digest = digest.clone();
    let max_len = u64::try_from(payload.len()).expect("payload length");
    let reader_done = contender_done_tx.clone();
    let reader = std::thread::spawn(move || {
        let outcome = reader_store.read_with_bounded(&reader_digest, OnDamage::Remove, max_len);
        let _ = reader_done.send(());
        outcome
    });
    // Rendezvous the stale reader BEFORE the pathname removal below: it has
    // opened/hashed the old inode and is parked in the repair flock.
    wait_for_repair_lock_rendezvous(&lock_path, Duration::from_secs(15));

    // Simulate the old GC/publish window: the stale reader still pins the old
    // inode, while its pathname is removed before the replacement hard-link.
    fs::remove_file(&object_path).expect("remove old pathname under test lock");
    let publisher_store = Arc::clone(&store);
    let (staged_path, staged_file, verified) = stage_verified_publish(&store, &payload);
    let publisher_done = contender_done_tx.clone();
    let publisher = std::thread::spawn(move || -> Result<(), CasError> {
        let outcome = publisher_store.publish(&staged_path, &staged_file, &verified);
        let _ = publisher_done.send(());
        outcome.map(|_| ())
    });
    wait_for_repair_lock_syscall_waiters(&lock_path, Duration::from_secs(15), 2);
    assert_repair_contender_still_blocked(&contender_done_rx, Duration::from_millis(250));
    assert!(
        !object_path.exists(),
        "publish must not hard-link while blocked on the repair lock"
    );

    drop(test_lock);
    assert_repair_contender_completed(&contender_done_rx, Duration::from_secs(20));
    assert_repair_contender_completed(&contender_done_rx, Duration::from_secs(20));
    publisher
        .join()
        .expect("publisher thread joined")
        .unwrap_or_else(|error| panic!("publish failed: {error}"));
    let reader_result = reader.join().expect("reader thread joined");
    assert!(
        matches!(reader_result, Err(CasError::Mismatch { .. })),
        "stale reader must report its original mismatch, got {reader_result:?}"
    );
    assert_eq!(
        store
            .read(&digest)
            .expect("new hard-linked object survives"),
        payload
    );
    let final_identity = {
        let meta = fs::symlink_metadata(&object_path).expect("final object");
        (meta.dev(), meta.ino())
    };
    assert_ne!(
        final_identity, old_identity,
        "publish must preserve the newly hard-linked inode"
    );
}
