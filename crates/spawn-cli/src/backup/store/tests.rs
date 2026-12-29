//! Contract matrices for the backup store layer over an in-memory bucket.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::{
    Bucket, Entry, Head, Keys, Listed, Plan, Put, Reader, Source, Store, Verified, claude_dir,
    create_list, group, hmac_sha256, may_write, older_key, plan, plan_lines, plan_summary,
    put_summary, random_hex, ranges, resolve_store_credential_path, sources, store_r2, write_list,
};
#[cfg(target_os = "linux")]
use super::{restore, restore_with};
use crate::backup::{hex, md5_hex};
use crate::test_scratch::TestScratch;

#[derive(Default)]
struct Memory {
    objects: RefCell<BTreeMap<String, (Vec<u8>, String)>>,
    writes: RefCell<BTreeMap<String, u32>>,
}

impl Bucket for Memory {
    fn put_new(&self, key: &str, file: &Path, sha256: &str) -> Result<Put, String> {
        let mut objs = self.objects.borrow_mut();
        if objs.contains_key(key) {
            return Ok(Put::Existed);
        }
        objs.insert(
            key.into(),
            (fs::read(file).map_err(|e| e.to_string())?, sha256.into()),
        );
        *self.writes.borrow_mut().entry(key.into()).or_default() += 1;
        Ok(Put::Written)
    }
}

impl Reader for Memory {
    fn head(&self, key: &str) -> Result<Option<Head>, String> {
        Ok(self.objects.borrow().get(key).map(|(b, s)| Head {
            length: b.len() as u64,
            etag: md5_hex(b),
            sha256: s.clone(),
        }))
    }
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        Ok(self.objects.borrow().get(key).map(|(b, _)| b.clone()))
    }
    fn list(&self, prefix: &str) -> Result<Vec<Listed>, String> {
        Ok(self
            .objects
            .borrow()
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, (b, _))| Listed {
                key: k.clone(),
                size: b.len() as u64,
                etag: md5_hex(b),
            })
            .collect())
    }
}

const MARK: &[u8] = b"sealed:";
fn seal(inp: &Path, out: &Path) -> Result<(), String> {
    let mut b = MARK.to_vec();
    b.extend(fs::read(inp).map_err(|e| e.to_string())?);
    fs::write(out, b).map_err(|e| e.to_string())
}
fn open(inp: &Path, out: &Path) -> Result<(), String> {
    let b = fs::read(inp).map_err(|e| e.to_string())?;
    fs::write(out, b.strip_prefix(MARK).ok_or("not sealed")?).map_err(|e| e.to_string())
}
fn scratch(name: &str) -> TestScratch {
    TestScratch::new("backup-store", name)
}
fn keys() -> Keys {
    Keys {
        prefix: "locktest/t/".into(),
        area: "transcripts".into(),
        host: "h".into(),
        account: "a".into(),
    }
}
fn store<'a, B: Reader>(bucket: &'a B, work: &'a Path) -> Store<'a, B> {
    Store {
        bucket,
        keys: keys(),
        name_key: [7; 32],
        seal: &seal,
        open: &open,
        scratch: work,
        nonce: &|| random_hex(4),
    }
}
fn listed(dir: &Path) -> Vec<Source> {
    let mut said = Vec::new();
    sources("transcripts", dir, &mut said).unwrap()
}
fn set_mtime(path: &Path, secs: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
        .unwrap();
}

macro_rules! delegate_reader {
    ($ty:ty, $field:tt $(, $extra:item)*) => {
        impl Reader for $ty {
            fn head(&self, k: &str) -> Result<Option<Head>, String> {
                self.$field.head(k)
            }
            fn get(&self, k: &str) -> Result<Option<Vec<u8>>, String> {
                self.$field.get(k)
            }
            fn list(&self, p: &str) -> Result<Vec<Listed>, String> {
                self.$field.list(p)
            }
            $($extra)*
        }
    };
}

struct Sealed<'a>(&'a Memory, &'static str);
delegate_reader!(
    Sealed<'_>,
    0,
    fn sealed_with(&self, _: &str) -> Result<String, String> {
        crate::backup::key_name(Some(self.1))
    }
);

struct Multipart {
    inner: Memory,
    only_key: Option<String>,
}
impl Bucket for Multipart {
    fn put_new(&self, k: &str, f: &Path, s: &str) -> Result<Put, String> {
        self.inner.put_new(k, f, s)
    }
}
impl Reader for Multipart {
    fn head(&self, k: &str) -> Result<Option<Head>, String> {
        Ok(self.inner.head(k)?.map(|h| {
            if self.only_key.as_deref().is_none_or(|t| t == k) {
                Head {
                    etag: format!("{}-2", h.etag),
                    ..h
                }
            } else {
                h
            }
        }))
    }
    fn get(&self, k: &str) -> Result<Option<Vec<u8>>, String> {
        self.inner.get(k)
    }
    fn list(&self, p: &str) -> Result<Vec<Listed>, String> {
        self.inner.list(p)
    }
}

struct Raced {
    inner: Memory,
    key: String,
    theirs: Vec<u8>,
}
impl Bucket for Raced {
    fn put_new(&self, k: &str, f: &Path, s: &str) -> Result<Put, String> {
        if k == self.key {
            self.inner
                .objects
                .borrow_mut()
                .entry(k.into())
                .or_insert_with(|| (self.theirs.clone(), "theirs".into()));
        }
        self.inner.put_new(k, f, s)
    }
}
delegate_reader!(Raced, inner);

struct Refusing<'a>(&'a Memory);
impl Bucket for Refusing<'_> {
    fn put_new(&self, k: &str, _: &Path, _: &str) -> Result<Put, String> {
        panic!("plan wrote {k}");
    }
}
delegate_reader!(Refusing<'_>, 0);

#[test]
fn store_hmac_plan_and_allowlist_contract() {
    // 1. RFC 4231 HMAC + plan()/ranges() + may_write() allow-list matrix
    assert_eq!(
        hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    let last = Entry {
        path: "a".into(),
        size: 10,
        mtime_ns: 5,
        sha256: "x".into(),
        segments: vec![],
    };
    let never = |_: &Entry| -> Result<bool, String> { panic!("not asked") };
    assert_eq!(plan(None, 3, 1, never), Ok(Plan::Whole));
    assert_eq!(plan(Some(&last), 10, 5, never), Ok(Plan::Unchanged));
    assert_eq!(
        plan(Some(&last), 12, 6, |_| Ok(true)),
        Ok(Plan::Append { from: 10 })
    );
    assert_eq!(plan(Some(&last), 12, 6, |_| Ok(false)), Ok(Plan::Whole));
    assert_eq!(plan(Some(&last), 10, 6, never), Ok(Plan::Whole));
    assert_eq!(plan(Some(&last), 4, 6, never), Ok(Plan::Whole));
    assert_eq!(
        (ranges(10, 25, 10), ranges(0, 0, 10)),
        (vec![(10, 10), (20, 5)], vec![])
    );

    let switches = [None, Some("0"), Some("1")];
    let buckets = [
        "b-keep",
        "b-work",
        "b-store",
        "b",
        "b-work-keep",
        "b-keep-work",
        "",
    ];
    let cells = [
        ("", "transcripts"),
        ("", "sessions"),
        ("", "artifacts"),
        ("", ""),
        ("locktest/r/", "transcripts"),
        ("locktest/r/", "sessions"),
        ("locktest/r/", "artifacts"),
        ("probe/r/", "transcripts"),
        ("probe/r/", "sessions"),
        ("locktestx/", "transcripts"),
        ("other/", "transcripts"),
        ("artifacts/", "transcripts"),
        ("transcripts/", "sessions"),
    ];
    let mut allowed = Vec::new();
    for sw in switches {
        for b in buckets {
            for (p, a) in cells {
                match may_write(p, a, b, sw) {
                    Ok(()) => allowed.push((sw, b, p, a)),
                    Err(e) => assert!(e.starts_with("refused") && (b.len() < 2 || !e.contains(b))),
                }
            }
        }
    }
    let mut expected = Vec::new();
    for sw in switches {
        for b in ["b-work", "b-keep-work"] {
            for p in ["locktest/r/", "probe/r/"] {
                for a in ["transcripts", "sessions"] {
                    expected.push((sw, b, p, a));
                }
            }
        }
    }
    for b in ["b-keep", "b-work-keep"] {
        for a in ["transcripts", "sessions"] {
            expected.push((Some("1"), b, "", a));
        }
    }
    allowed.sort();
    expected.sort();
    assert_eq!(allowed, expected);
}

#[test]
fn store_put_append_dedup_and_verify_contract() {
    // 2. Incremental put, append, rewrite, truncate, dedup, verify, ciphertext sha256 & HMAC naming
    let (dir, work) = (scratch("put"), scratch("put-w"));
    let bucket = Memory::default();
    let st = store(&bucket, &work);
    fs::create_dir_all(dir.join("agent_x")).unwrap();
    let (a, b) = (dir.join("agent_x/a.jsonl"), dir.join("agent_x/b.jsonl"));
    fs::write(&a, b"line 1\nline 2\n").unwrap();
    fs::write(&b, b"memory v1\n").unwrap();

    let r1 = st.put(&listed(&dir), 1_000).unwrap();
    assert_eq!((r1.files, r1.whole, r1.segments_written), (2, 2, 2));
    let r2 = st.put(&listed(&dir), 2_000).unwrap();
    assert_eq!(
        (r2.unchanged, r2.segments_written, r2.segments_found),
        (2, 0, 0)
    );
    assert_ne!(r2.manifest, r1.manifest);

    fs::write(&a, b"line 1\nline 2\nline 3\n").unwrap();
    set_mtime(&a, 100);
    let r3 = st.put(&listed(&dir), 3_000).unwrap();
    assert_eq!((r3.appended, r3.segments_written), (1, 1));
    let ea = st
        .newest()
        .unwrap()
        .unwrap()
        .1
        .files
        .into_iter()
        .find(|e| e.path == "agent_x/a.jsonl")
        .unwrap();
    assert_eq!(
        (
            ea.segments.len(),
            ea.segments[1].offset,
            ea.segments[1].length
        ),
        (2, 14, 7)
    );
    assert_eq!(st.rebuild(&ea).unwrap(), b"line 1\nline 2\nline 3\n");

    fs::write(&b, b"memory v2\n").unwrap();
    set_mtime(&b, 200);
    assert_eq!(st.put(&listed(&dir), 4_000).unwrap().whole, 1);
    fs::write(&a, b"line 1\n").unwrap();
    set_mtime(&a, 300);
    assert_eq!(st.put(&listed(&dir), 5_000).unwrap().whole, 1);
    fs::write(dir.join("agent_x/c.jsonl"), b"memory v2\n").unwrap();
    let r6 = st.put(&listed(&dir), 6_000).unwrap();
    assert_eq!((r6.whole, r6.segments_written), (1, 0));
    assert!(bucket.writes.borrow().values().all(|c| *c == 1));
    assert_eq!(
        bucket
            .list("locktest/t/transcripts/manifests/h/a/")
            .unwrap()
            .len(),
        6
    );

    let (_, newest) = st.newest().unwrap().unwrap();
    assert_eq!(
        st.verify(&newest).unwrap(),
        Verified {
            named: 2,
            present: 2,
            missing: 0,
            wrong: 0,
            unnamed: 3,
            hashed: 3
        }
    );
    for (k, (bytes, sha)) in bucket.objects.borrow().iter() {
        let plain = bytes.strip_prefix(MARK).unwrap();
        assert!(sha != &hex(&Sha256::digest(plain)) && sha == &hex(&Sha256::digest(bytes)));
        if k.contains("/segments/") {
            assert!(k.ends_with(&hex(&hmac_sha256(&[7; 32], plain))));
        }
    }
    bucket
        .objects
        .borrow_mut()
        .remove(&st.keys.segment(&newest.files[0].segments[0].name));
    assert_eq!(st.verify(&newest).unwrap().missing, 1);
}

#[test]
fn store_manifest_generation_and_key_rotation_contract() {
    // 3. Newest manifest ordering by generation (even same ms reversed nonce) + old-form skip + version check
    let (d2, w2) = (scratch("gen"), scratch("gen-w"));
    let b2 = Memory::default();
    let suffixes = RefCell::new(vec!["10000000", "f0000000"]);
    let nonce = || {
        suffixes
            .borrow_mut()
            .pop()
            .map(str::to_string)
            .ok_or_else(|| "empty".into())
    };
    let st2 = Store {
        nonce: &nonce,
        ..store(&b2, &w2)
    };
    fs::create_dir_all(d2.join("agent_x")).unwrap();
    fs::write(d2.join("agent_x/a.jsonl"), b"one\n").unwrap();
    let f1 = st2.put(&listed(&d2), 7_000).unwrap();
    fs::write(d2.join("agent_x/a.jsonl"), b"one\ntwo\n").unwrap();
    set_mtime(&d2.join("agent_x/a.jsonl"), 100);
    let f2 = st2.put(&listed(&d2), 7_000).unwrap();
    assert!(
        f1.manifest.ends_with("-f0000000.json.gpg") && f2.manifest.ends_with("-10000000.json.gpg")
    );
    let (nk, nm) = st2.newest().unwrap().unwrap();
    assert_eq!(
        (nk.as_str(), nm.generation, nm.files[0].size),
        (f2.manifest.as_str(), 2, 8)
    );
    b2.objects.borrow_mut().insert(
        format!("{}20261112T163117Z-abcd.json.gpg", st2.keys.manifests()),
        (b"sealed:bad".to_vec(), String::new()),
    );
    assert_eq!(st2.newest().unwrap().unwrap().0, f2.manifest);
    let mut old_v = nm.clone();
    old_v.version = 1;
    let mut sealed_v = MARK.to_vec();
    sealed_v.extend(serde_json::to_vec(&old_v).unwrap());
    b2.objects.borrow_mut().insert(
        format!("{}000000000009-x-y.json.gpg", st2.keys.manifests()),
        (sealed_v, String::new()),
    );
    assert!(st2.newest().unwrap_err().contains("is of version 1, not 2"));

    // 4. Key rotation: after another key's manifest, every file put whole under new key & older_key() check
    let (dk, wk) = (scratch("rot"), scratch("rot-w"));
    let bk = Memory::default();
    fs::write(dk.join("a.jsonl"), b"line 1\n").unwrap();
    fs::write(dk.join("b.jsonl"), b"memory\n").unwrap();
    let srcs = listed(&dk);
    let old_s = store(&bk, &wk);
    assert_eq!(older_key(&old_s, "k2"), Ok(None));
    old_s.put(&srcs, 1_000).unwrap();
    assert_eq!(older_key(&old_s, "k1"), Ok(None));
    let (_, last_m) = old_s.newest().unwrap().unwrap();
    let old_segs: Vec<String> = last_m
        .files
        .iter()
        .flat_map(|e| e.segments.iter().map(|s| s.name.clone()))
        .collect();
    let mut new_s = store(&bk, &wk);
    new_s.name_key = [9; 32];
    assert_eq!(
        new_s
            .plan_after(&srcs, Some(&last_m), true)
            .unwrap()
            .unchanged,
        2
    );
    let pl = new_s.plan_after(&srcs, Some(&last_m), false).unwrap();
    assert_eq!((pl.unchanged, pl.whole, pl.send), (0, 2, pl.bytes));
    let pc = new_s.put_after(&srcs, 2_000, Some(&last_m), false).unwrap();
    assert_eq!((pc.whole, pc.segments_found), (2, 0));
    let (_, made) = new_s.newest().unwrap().unwrap();
    assert_eq!(made.generation, last_m.generation + 1);
    assert!(
        made.files
            .iter()
            .flat_map(|e| &e.segments)
            .all(|s| !old_segs.contains(&s.name))
    );

    let sealed_r = Sealed(&bk, "k9");
    let reading = store(&sealed_r, &wk);
    assert_eq!(older_key(&reading, "k9"), Ok(None));
    assert!(
        older_key(&reading, "k2")
            .unwrap_err()
            .contains("is sealed with k9")
    );
}

#[test]
fn store_sessions_discovery_and_claude_dir_contract() {
    // 5. Sessions discovery (3 places, symlink skip & symlinked root refusal) + claude_dir resolution
    let sh = scratch("sess");
    fs::create_dir_all(sh.join("projects/p")).unwrap();
    fs::create_dir_all(sh.join("file-history/f")).unwrap();
    fs::create_dir_all(sh.join("other")).unwrap();
    for (p, b) in [
        ("projects/p/s.jsonl", "s"),
        ("projects/p/MEMORY.md", "m"),
        ("file-history/f/1", "1"),
        ("history.jsonl", "h"),
        ("other/secret", "no"),
        (".credentials.json", "no"),
    ] {
        fs::write(sh.join(p), b).unwrap();
    }
    std::os::unix::fs::symlink(sh.join("other/secret"), sh.join("projects/p/link")).unwrap();
    let mut said = Vec::new();
    let found: Vec<String> = sources("sessions", &sh, &mut said)
        .unwrap()
        .into_iter()
        .map(|s| s.path)
        .collect();
    assert_eq!(
        found,
        [
            "file-history/f/1",
            "history.jsonl",
            "projects/p/MEMORY.md",
            "projects/p/s.jsonl"
        ]
    );
    assert!(
        said.iter()
            .any(|l| l.contains("projects/p/link (a symlink)"))
    );
    for bad_root in ["projects", "file-history"] {
        let h2 = scratch(&format!("sr-{bad_root}"));
        std::os::unix::fs::symlink(&*sh, h2.join(bad_root)).unwrap();
        assert!(
            sources("sessions", &h2, &mut said)
                .unwrap_err()
                .contains("a symlink is refused")
        );
    }
    let home = Path::new("/home/o");
    assert_eq!(
        claude_dir(
            |k| (k == "SPAWN_CLAUDE_CONFIG_DIR").then(|| "/data/fleet/".into()),
            home
        ),
        PathBuf::from("/data/fleet")
    );
    assert_eq!(
        claude_dir(|_| None, home),
        PathBuf::from("/home/o/.local/state/spawn/claude-config")
    );
    for v in ["inherit", "host", "rel"] {
        assert_eq!(
            claude_dir(|k| (k == "SPAWN_CLAUDE_CONFIG_DIR").then(|| v.into()), home),
            PathBuf::from("/home/o/.claude")
        );
    }
}

#[test]
fn store_verify_multipart_etag_adoption_and_credentials_contract() {
    // 1. Verify detects unsampled object corruption (same-size MD5 mismatch & size mismatch)
    let (dir, work) = (scratch("a30"), scratch("a30-w"));
    let bucket = Memory::default();
    let st = store(&bucket, &work);
    fs::create_dir_all(dir.join("agent_x")).unwrap();
    for (n, body) in [
        ("a", "aaaaaaaa\n"),
        ("b", "bbbbbbbbbb\n"),
        ("c", "cccccccccccccc\n"),
        ("d", "ddd\n"),
    ] {
        fs::write(dir.join(format!("agent_x/{n}.jsonl")), body).unwrap();
    }
    st.put(&listed(&dir), 1_000).unwrap();
    let (_, newest) = st.newest().unwrap().unwrap();
    assert_eq!(
        (
            st.verify(&newest).unwrap().named,
            st.verify(&newest).unwrap().hashed
        ),
        (4, 3)
    );
    let dk = st.keys.segment(
        &newest
            .files
            .iter()
            .find(|e| e.path == "agent_x/d.jsonl")
            .unwrap()
            .segments[0]
            .name,
    );
    let orig = bucket.objects.borrow()[&dk].clone();
    let mut flip = orig.0.clone();
    *flip.last_mut().unwrap() ^= 1;
    bucket
        .objects
        .borrow_mut()
        .insert(dk.clone(), (flip, orig.1.clone()));
    let bad = st.verify(&newest).unwrap();
    assert_eq!(
        (bad.wrong, bad.present, bad.hashed, bad.ok()),
        (1, 3, 0, false)
    );
    let mut longer = orig.0.clone();
    longer.push(b'x');
    bucket
        .objects
        .borrow_mut()
        .insert(dk.clone(), (longer, orig.1.clone()));
    assert_eq!(st.verify(&newest).unwrap().wrong, 1);
    bucket.objects.borrow_mut().insert(dk.clone(), orig);
    assert!(st.verify(&newest).unwrap().ok());

    // 2. Multipart ETag refused on both fresh PUT and found-object HEAD
    let mp_all = Multipart {
        inner: Memory::default(),
        only_key: None,
    };
    assert!(
        store(&mp_all, &work)
            .put(&listed(&dir), 1_000)
            .unwrap_err()
            .contains("not one PUT's MD5")
    );
    let mp_found = Multipart {
        inner: Memory::default(),
        only_key: Some(dk.clone()),
    };
    mp_found
        .inner
        .objects
        .borrow_mut()
        .insert(dk.clone(), (b"sealed:ddd\n".to_vec(), "theirs".into()));
    let err = store(&mp_found, &work)
        .put(&listed(&dir), 1_000)
        .unwrap_err();
    assert!(err.starts_with(&dk) && err.contains("not one PUT's MD5"));
    verify_store_adoption_and_race(&dir, &work, &dk);
}

fn verify_store_adoption_and_race(dir: &Path, work: &Path, dk: &str) {
    // 3. Adoption on HEAD and on 412 race: matching content adopted, mismatch refused & never overwritten
    for (seeded, ok) in [
        (b"sealed:ddd\n".to_vec(), true),
        (b"sealed:eee\n".to_vec(), false),
    ] {
        let bm = Memory::default();
        bm.objects
            .borrow_mut()
            .insert(dk.to_string(), (seeded.clone(), "theirs".into()));
        let res = store(&bm, work).put(&listed(dir), 1_000);
        if ok {
            assert_eq!(res.unwrap().segments_found, 1);
        } else {
            assert!(res.unwrap_err().contains("not this segment"));
        }
        assert_eq!(bm.objects.borrow()[dk].0, seeded);

        let br = Raced {
            inner: Memory::default(),
            key: dk.to_string(),
            theirs: seeded.clone(),
        };
        let res = store(&br, work).put(&listed(dir), 1_000);
        if ok {
            assert_eq!(res.unwrap().segments_found, 1);
        } else {
            assert!(res.unwrap_err().contains("not this segment"));
        }
        assert_eq!(br.inner.objects.borrow()[dk].0, seeded);
    }
}

#[test]
fn store_credentials_mode_and_keep_precedence_contract() {
    // 4. Store credentials: listed bucket, mode 600, no value leak, Keep r2-store.credentials precedence
    let cd = scratch("cred");
    let env_f = cd.join("r2-store.env");
    let full = "R2_ENDPOINT=https://made-up.example\nR2_ACCESS_KEY_ID=made-up-id\nR2_SECRET_ACCESS_KEY=made-up-secret\nR2_BUCKETS=b-store,b-keep,b-work\n";
    fs::write(&env_f, full).unwrap();
    fs::set_permissions(&env_f, fs::Permissions::from_mode(0o600)).unwrap();
    let r2 = store_r2(&env_f, Some("b-work")).unwrap();
    assert_eq!(
        (r2.bucket.as_str(), r2.access_key.as_str()),
        ("b-work", "made-up-id")
    );
    let e_unlisted = store_r2(&env_f, Some("b-other")).unwrap_err();
    let e_none = store_r2(&env_f, None).unwrap_err();
    fs::write(
        &env_f,
        full.replace("R2_SECRET_ACCESS_KEY=made-up-secret\n", ""),
    )
    .unwrap();
    let e_missing = store_r2(&env_f, Some("b-work")).unwrap_err();
    fs::write(&env_f, full).unwrap();
    fs::set_permissions(&env_f, fs::Permissions::from_mode(0o644)).unwrap();
    let e_mode = store_r2(&env_f, Some("b-work")).unwrap_err();
    assert!(
        e_unlisted.contains("does not list")
            && e_none.contains("SPAWN_STORE_BUCKET is required")
            && e_missing.contains("R2_SECRET_ACCESS_KEY is not set")
            && e_mode.contains("must be 600")
    );
    for e in [&e_unlisted, &e_none, &e_missing, &e_mode] {
        for secret in [
            "made-up.example",
            "made-up-id",
            "made-up-secret",
            "b-store",
            "b-keep",
            "b-other",
        ] {
            assert!(!e.contains(secret));
        }
    }
    let (home, cdir) = (cd.join("home"), cd.join("keep"));
    fs::create_dir_all(home.join(".config/spawn")).unwrap();
    fs::create_dir_all(&cdir).unwrap();
    assert_eq!(
        resolve_store_credential_path(Some(&cdir), None, &home).unwrap(),
        home.join(".config/spawn/r2-store.env")
    );
    let kfile = cdir.join("r2-store.credentials");
    fs::write(&kfile, "R2_ENDPOINT=https://keep.example\nR2_ACCESS_KEY_ID=kid\nR2_SECRET_ACCESS_KEY=ksecret\nR2_BUCKETS=b-work\n").unwrap();
    fs::set_permissions(&kfile, fs::Permissions::from_mode(0o400)).unwrap();
    let chosen = resolve_store_credential_path(Some(&cdir), Some(env_f), &home).unwrap();
    assert_eq!(
        (
            chosen.as_path(),
            store_r2(&chosen, Some("b-work"))
                .unwrap()
                .access_key
                .as_str()
        ),
        (kfile.as_path(), "kid")
    );
    fs::set_permissions(&kfile, fs::Permissions::from_mode(0o640)).unwrap();
    let ke = resolve_store_credential_path(Some(&cdir), None, &home).unwrap_err();
    assert!(ke.starts_with("credential r2-store.credentials") && !ke.contains("ksecret"));
}

#[test]
fn store_plan_dry_run_groups_and_private_list_contract() {
    // Group naming rules
    for (area, path, exp) in [
        ("transcripts", "agent_x/a.jsonl", "agent_x"),
        ("transcripts", "loose.jsonl", "(top)"),
        (
            "sessions",
            "projects/-home-x/sub/t.jsonl",
            "projects/-home-x",
        ),
        ("sessions", "file-history/u1/h@v1", "file-history/u1"),
        ("sessions", "projects/x.jsonl", "projects"),
        ("sessions", "history.jsonl", "history.jsonl"),
        ("sessions", "other.jsonl", "(top)"),
    ] {
        assert_eq!(group(area, path), exp);
    }

    // Plan dry-run sends nothing, matches subsequent put, redacts filenames, and writes private 0600 list
    let (dir, work) = (scratch("plan"), scratch("plan-w"));
    let bucket = Memory::default();
    fs::create_dir_all(dir.join("agent_x")).unwrap();
    fs::create_dir_all(dir.join("agent_y")).unwrap();
    fs::write(dir.join("agent_x/secret-a.jsonl"), b"aaaa\n").unwrap();
    fs::write(dir.join("agent_x/secret-b.jsonl"), b"bbbb\n").unwrap();
    fs::write(dir.join("agent_y/secret-c.jsonl"), b"cccc\n").unwrap();
    std::os::unix::fs::symlink(
        dir.join("agent_y/secret-c.jsonl"),
        dir.join("agent_y/secret-link"),
    )
    .unwrap();

    for round in 0..2 {
        if round == 1 {
            fs::write(dir.join("agent_x/secret-a.jsonl"), b"aaaa\nmore\n").unwrap();
            set_mtime(&dir.join("agent_x/secret-a.jsonl"), 2_000_000_000);
            fs::write(dir.join("agent_x/secret-b.jsonl"), b"BB\n").unwrap();
            set_mtime(&dir.join("agent_x/secret-b.jsonl"), 2_000_000_000);
            fs::write(dir.join("agent_y/secret-d.jsonl"), b"dddddd\n").unwrap();
        }
        let mut said = Vec::new();
        let sel = sources("transcripts", &dir, &mut said).unwrap();
        let before = bucket.objects.borrow().clone();
        let refusing = Refusing(&bucket);
        let planned = store(&refusing, &work).plan(&sel).unwrap();
        assert_eq!(*bucket.objects.borrow(), before);
        let lines = plan_lines("transcripts", "work", "locktest/t/", &said, &planned);
        assert!(lines.iter().all(|l| !l.contains("secret")));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("1 entry(ies) skipped as put skips them (a symlink)"))
        );

        let put = store(&bucket, &work).put(&sel, 1_000 + round).unwrap();
        assert_eq!(
            (
                planned.files,
                planned.unchanged,
                planned.appended,
                planned.whole
            ),
            (put.files, put.unchanged, put.appended, put.whole)
        );
        assert_eq!(
            plan_summary(&planned).split(';').next(),
            put_summary(&put).split(';').next()
        );
        if round == 1 {
            assert_eq!(
                (
                    planned.unchanged,
                    planned.appended,
                    planned.whole,
                    planned.send
                ),
                (1, 1, 2, 15)
            );
        }
    }

    // --list creates 0600 file once and refuses existing file/symlink
    let list_p = work.join("list.txt");
    let mut f = create_list(&list_p).unwrap();
    write_list(&mut f, &[("a/b.jsonl".into(), 3), ("tab\tname".into(), 0)]).unwrap();
    assert_eq!(
        fs::read_to_string(&list_p).unwrap(),
        "3\t\"a/b.jsonl\"\n0\t\"tab\\tname\"\n"
    );
    assert_eq!(
        fs::metadata(&list_p).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(
        create_list(&list_p)
            .unwrap_err()
            .contains("never written over")
    );
    let link = work.join("link.txt");
    std::os::unix::fs::symlink(work.join("target.txt"), &link).unwrap();
    assert!(create_list(&link).is_err() && !work.join("target.txt").exists());
}

#[test]
#[cfg(target_os = "linux")]
fn store_restore_symlink_partial_and_otmpfile_atomicity_contract() {
    let (into, elsewhere) = (scratch("rest"), scratch("rest-else"));
    restore(&into, "projects/p/s.jsonl", b"bytes").unwrap();
    assert_eq!(fs::read(into.join("projects/p/s.jsonl")).unwrap(), b"bytes");

    // Refuses symlinked parent, deep symlinked parent, dangling target, existing file, path traversal
    std::os::unix::fs::symlink(&*elsewhere, into.join("linked")).unwrap();
    assert!(
        restore(&into, "linked/s.jsonl", b"bytes")
            .unwrap_err()
            .starts_with("refused")
            && !elsewhere.join("s.jsonl").exists()
    );
    fs::create_dir_all(into.join("deep")).unwrap();
    std::os::unix::fs::symlink(&*elsewhere, into.join("deep/linked")).unwrap();
    assert!(
        restore(&into, "deep/linked/x/s.jsonl", b"bytes").is_err() && !elsewhere.join("x").exists()
    );
    std::os::unix::fs::symlink(elsewhere.join("made"), into.join("dangling")).unwrap();
    assert!(
        restore(&into, "dangling", b"bytes")
            .unwrap_err()
            .contains("already holds")
            && !elsewhere.join("made").exists()
    );
    assert!(
        restore(&into, "projects/p/s.jsonl", b"ours")
            .unwrap_err()
            .contains("already holds")
    );
    assert!(
        restore(&into, "../out", b"bytes").is_err() && restore(&into, "/abs", b"bytes").is_err()
    );
}

#[test]
#[cfg(target_os = "linux")]
fn store_restore_partial_and_otmpfile_atomicity_contract() {
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::MetadataExt as _;

    let (into, elsewhere) = (scratch("rest-otmp"), scratch("rest-otmp-else"));
    // Failed write leaves partial, removes nothing; racing target leaves partial; O_TMPFILE ignores partial swap/symlink; fd tampering & wrong length refused
    fs::create_dir_all(into.join("p")).unwrap();
    fs::write(into.join("p/other.jsonl"), b"theirs").unwrap();
    let e_fail = restore_with(&into, "p/s.jsonl", b"whole", |f| {
        f.write_all(b"half")?;
        Err(std::io::Error::other("disk full"))
    })
    .unwrap_err();
    let partial = into.join("p/s.jsonl.spawn-store-get.partial");
    assert!(
        e_fail.contains("disk full")
            && fs::read(&partial).unwrap() == b"half"
            && fs::read(into.join("p/other.jsonl")).unwrap() == b"theirs"
    );
    assert!(
        restore(&into, "p/s.jsonl", b"whole")
            .unwrap_err()
            .contains("already holds")
    );

    let raced = into.join("p/r.jsonl");
    assert!(
        restore_with(&into, "p/r.jsonl", b"ours", |f| {
            fs::write(&raced, b"theirs")?;
            f.write_all(b"ours")
        })
        .unwrap_err()
        .contains("r.jsonl.spawn-store-get.partial")
    );
    assert_eq!(
        (
            fs::read(&raced).unwrap(),
            fs::read(into.join("p/r.jsonl.spawn-store-get.partial")).unwrap()
        ),
        (b"theirs".to_vec(), b"ours".to_vec())
    );

    let f_part = into.join("p/f.jsonl.spawn-store-get.partial");
    restore_with(&into, "p/f.jsonl", b"verified", |f| {
        f.write_all(b"verified")?;
        fs::write(&f_part, b"sub")
    })
    .unwrap();
    assert_ne!(
        fs::symlink_metadata(&f_part).unwrap().ino(),
        fs::symlink_metadata(into.join("p/f.jsonl")).unwrap().ino()
    );
    assert_eq!(
        (
            fs::read(into.join("p/f.jsonl")).unwrap(),
            fs::read(&f_part).unwrap()
        ),
        (b"verified".to_vec(), b"sub".to_vec())
    );

    let l_part = into.join("p/l.jsonl.spawn-store-get.partial");
    restore_with(&into, "p/l.jsonl", b"verified", |f| {
        f.write_all(b"verified")?;
        std::os::unix::fs::symlink(elsewhere.join("target"), &l_part)
    })
    .unwrap();
    assert_eq!(fs::read(into.join("p/l.jsonl")).unwrap(), b"verified");
    assert!(!elsewhere.join("target").exists());

    let e_mod = restore_with(&into, "p/c.jsonl", b"verified", |f| {
        f.write_all(b"verified")?;
        fs::OpenOptions::new()
            .write(true)
            .open(format!("/proc/self/fd/{}", f.as_raw_fd()))?
            .write_all(b"VERIFIED")
    })
    .unwrap_err();
    assert!(e_mod.contains("changed while written") && !into.join("p/c.jsonl").exists());
    assert!(
        restore_with(&into, "p/g.jsonl", b"verified", |f| f
            .write_all(b"verified!"))
        .unwrap_err()
        .contains("9 bytes, not the 8")
    );
    let taken = into.join("p/u.jsonl.spawn-store-get.partial");
    assert!(
        restore_with(&into, "p/u.jsonl", b"verified", |f| {
            f.write_all(b"ver")?;
            std::os::unix::fs::symlink(elsewhere.join("t2"), &taken)?;
            Err(std::io::Error::other("disk full"))
        })
        .unwrap_err()
        .contains("have no name")
            && !elsewhere.join("t2").exists()
    );
}

#[test]
fn store_name_key_requires_private_regular_file_without_following_links() {
    use super::name_key_of;
    let cd = scratch("name-key");
    let key = cd.join("backup.key.k1");
    let material = b"secret-key-material-for-store";
    fs::write(&key, material).unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    let want: [u8; 32] = Sha256::new()
        .chain_update(b"spawn store: segment names\0")
        .chain_update(material)
        .finalize()
        .into();
    assert_eq!(name_key_of(&key).unwrap(), want);
    for mode in [0o500, 0o700] {
        fs::set_permissions(&key, fs::Permissions::from_mode(mode)).unwrap();
        let err = name_key_of(&key).unwrap_err();
        assert!(
            err.contains("must be 600") && !err.contains("secret-key-material"),
            "{err}"
        );
    }
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    let link = cd.join("backup.key.link");
    std::os::unix::fs::symlink(&key, &link).unwrap();
    assert!(name_key_of(&link).is_err());
}

#[test]
fn store_key_and_credential_files_refuse_oversized_reads() {
    let cd = scratch("oversized");
    let huge_key = "k".repeat(crate::config::MAX_CREDENTIAL_BYTES + 1);
    let key = cd.join("backup.key.k1");
    fs::write(&key, &huge_key).unwrap();
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600)).unwrap();
    let err = super::name_key_of(&key).unwrap_err();
    assert!(err.contains("exceeds"), "{err}");
    let huge_env = format!(
        "R2_ENDPOINT=https://made-up.example\nR2_ACCESS_KEY_ID=made-up-id\nR2_SECRET_ACCESS_KEY=made-up-secret\nR2_BUCKETS=b-store\n{}",
        "#".repeat(crate::config::MAX_CREDENTIAL_BYTES)
    );
    let env_f = cd.join("r2-store.env");
    fs::write(&env_f, &huge_env).unwrap();
    fs::set_permissions(&env_f, fs::Permissions::from_mode(0o600)).unwrap();
    let err = store_r2(&env_f, Some("b-store")).unwrap_err();
    assert!(
        err.contains("exceeds") && !err.contains("made-up-secret"),
        "{err}"
    );
}
