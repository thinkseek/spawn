//! End-to-end isolated round-trip integration tests for `spawn backup cas` (`fm-cas/v1`).

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{Value, json};

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(name: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "spawn-cas-it-{name}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cas(sub: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spawn"))
        .args(["backup", "cas", sub])
        .args(args)
        .output()
        .expect("execute spawn")
}

fn cas_json(sub: &str, args: &[&str]) -> Value {
    let mut a = args.to_vec();
    a.push("--json");
    let out = cas(sub, &a);
    assert!(
        out.status.success(),
        "cas {sub} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("json")
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn write_file(path: &Path, bytes: &[u8], mode: u32, secs: u64, nanos: u32) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    let mut f = File::create(path).unwrap();
    f.write_all(bytes).unwrap();
    f.sync_all().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(not(unix))]
    let _ = mode;
    f.set_modified(UNIX_EPOCH + Duration::new(secs, nanos))
        .unwrap();
}

fn cas_path(store: &Path, key: &str, prefix: &str, dir: &str, ext: &str) -> PathBuf {
    let d = key.strip_prefix(prefix).expect("prefix");
    store
        .join("fm-cas/v1")
        .join(dir)
        .join(&d[..2])
        .join(format!("{d}{ext}"))
}

fn write_sample_fm(path: &Path) {
    let fm = json!({
        "schema_version": "fm-cas/v1",
        "features": [
            {"id": "core-storage", "title": "Recoverable Storage Core", "summary": "Deterministic CAS",
             "files": [{"path": "src/lib.rs", "status": "present"}, {"path": "bin/tool.sh", "status": "present"}, {"path": "docs/external-spec.md", "status": "external"}],
             "provenance": [{"kind": "objective", "reference": "objective:4/559", "title": "Slice C"}]},
            {"id": "binary-payloads", "title": "Binary and Large", "parent_id": "core-storage",
             "files": [{"path": "data/all_bytes.bin", "status": "present"}, {"path": "data/large_multi_chunk.bin", "status": "present"}, {"path": "data/empty.dat", "status": "present"}],
             "provenance": []}
        ],
        "relations": [{"from": "binary-payloads", "to": "core-storage", "kind": "depends_on"}],
        "boundaries": {"include_roots": ["src", "bin", "data"], "exclude_globs": ["target/**"]}
    });
    fs::write(path, serde_json::to_vec_pretty(&fm).unwrap()).unwrap();
}

fn seed_rich_tree(src: &Path, secs: u64, nanos: u32, all_mode: u32) -> (Vec<u8>, Vec<u8>) {
    let all_bytes: Vec<u8> = (0u8..=255).collect();
    let large: Vec<u8> = (0..4 * 1024 * 1024 + 128 * 1024)
        .map(|i| u8::try_from((i * 31) % 256).unwrap())
        .collect();
    for (rel, body, mode) in [
        (
            "src/lib.rs",
            b"pub fn answer() -> u32 { 42 }\n".as_slice(),
            0o644,
        ),
        ("bin/tool.sh", b"#!/bin/sh\nexit 0\n", 0o755),
        ("data/empty.dat", b"", 0o644),
        ("data/all_bytes.bin", &all_bytes, all_mode),
        ("data/large_multi_chunk.bin", &large, 0o644),
    ] {
        write_file(&src.join(rel), body, mode, secs, nanos);
    }
    fs::create_dir_all(src.join("empty_dirs/nested/leaf")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("../src/lib.rs", src.join("bin/lib_link")).unwrap();
    (all_bytes, large)
}

#[cfg(unix)]
fn chmod_tree(path: &Path, dir_mode: u32, file_mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::symlink_metadata(path).unwrap();
    if meta.file_type().is_dir() {
        if dir_mode & 0o200 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(dir_mode)).unwrap();
        }
        for e in fs::read_dir(path).unwrap() {
            chmod_tree(&e.unwrap().path(), dir_mode, file_mode);
        }
        fs::set_permissions(path, fs::Permissions::from_mode(dir_mode)).unwrap();
    } else if meta.file_type().is_file() {
        fs::set_permissions(path, fs::Permissions::from_mode(file_mode)).unwrap();
    }
}

fn verify_restored_tree(restored: &Path, all_bytes: &[u8], large: &[u8], secs: u64, nanos: u32) {
    assert_eq!(
        fs::read(restored.join("src/lib.rs")).unwrap(),
        b"pub fn answer() -> u32 { 42 }\n"
    );
    assert_eq!(
        fs::read(restored.join("data/all_bytes.bin")).unwrap(),
        all_bytes
    );
    assert_eq!(
        fs::read(restored.join("data/large_multi_chunk.bin")).unwrap(),
        large
    );
    assert!(restored.join("empty_dirs/nested/leaf").is_dir());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::symlink_metadata(restored.join("bin/tool.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            fs::read_link(restored.join("bin/lib_link")).unwrap(),
            PathBuf::from("../src/lib.rs")
        );
    }
    let mtime_ns = fs::symlink_metadata(restored.join("src/lib.rs"))
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    assert_eq!(
        mtime_ns,
        u128::from(secs) * 1_000_000_000 + u128::from(nanos)
    );
}

fn snap_with_fm(source: &Path, store: &Path, graph: &Path) -> Value {
    cas_json(
        "snapshot",
        &[
            "--source",
            s(source),
            "--store",
            s(store),
            "--fm-graph",
            s(graph),
        ],
    )
}

#[test]
fn deterministic_roundtrip_readonly_store_and_resnapshot_contract() {
    let sc = ScratchDir::new("roundtrip");
    let (src, st_a, st_b, st_re, fm) = (
        sc.path().join("src"),
        sc.path().join("a"),
        sc.path().join("b"),
        sc.path().join("re"),
        sc.path().join("fm.json"),
    );
    let ts = (1_750_000_000u64, 123_456_789u32);
    let (all_bytes, large) = seed_rich_tree(&src, ts.0, ts.1, 0o444);
    write_sample_fm(&fm);

    let kr = cas_json(
        "key-of",
        &[
            "--file",
            s(&src.join("data/large_multi_chunk.bin")),
            "--logical-path",
            "data/large_multi_chunk.bin",
        ],
    );
    assert_eq!(
        (
            &kr["schema_version"],
            kr["size"].as_u64(),
            kr["chunks"].as_array().unwrap().len()
        ),
        (&json!("fm-cas/v1"), Some(large.len() as u64), 2)
    );
    assert!(
        kr["blob_key"]
            .as_str()
            .unwrap()
            .starts_with("fm-cas/v1/blob/sha256/")
            && kr["logical_file_id"]
                .as_str()
                .unwrap()
                .starts_with("fm-cas/v1/logical/sha256/")
    );

    let (snap_a, snap_b) = (
        snap_with_fm(&src, &st_a, &fm),
        snap_with_fm(&src, &st_b, &fm),
    );
    assert_eq!(
        (
            &snap_a["snapshot_key"],
            &snap_a["fm_graph_key"],
            &snap_a["chunks_written"]
        ),
        (&snap_b["snapshot_key"], &snap_b["fm_graph_key"], &json!(2))
    );
    verify_readonly_restore(&sc, (&st_a, &st_re), &snap_a, (&all_bytes, &large), ts);
}

fn verify_readonly_restore(
    sc: &ScratchDir,
    (st_a, st_re): (&Path, &Path),
    snap_a: &Value,
    (all_bytes, large): (&[u8], &[u8]),
    ts: (u64, u32),
) {
    let (restored, restored_fm) = (
        sc.path().join("restored"),
        sc.path().join("restored_fm.json"),
    );
    let sk = snap_a["snapshot_key"].as_str().unwrap();
    #[cfg(unix)]
    chmod_tree(st_a, 0o555, 0o444);
    let ver = cas_json("verify", &["--store", s(st_a), "--snapshot", sk]);
    assert_eq!(
        (
            &ver["verified"],
            &ver["chunks_verified"],
            &ver["features_verified"]
        ),
        (&json!(true), &json!(2), &json!(2))
    );
    let res = cas_json(
        "restore",
        &[
            "--store",
            s(st_a),
            "--snapshot",
            sk,
            "--into",
            s(&restored),
            "--restore-fm",
            s(&restored_fm),
        ],
    );
    assert_eq!(
        (&res["snapshot_key"], &res["fm_graph_key"]),
        (&json!(sk), &snap_a["fm_graph_key"])
    );
    #[cfg(unix)]
    chmod_tree(st_a, 0o755, 0o644);
    verify_restored_tree(&restored, all_bytes, large, ts.0, ts.1);

    let refuse = cas(
        "restore",
        &["--store", s(st_a), "--snapshot", sk, "--into", s(&restored)],
    );
    assert!(
        !refuse.status.success() && String::from_utf8_lossy(&refuse.stderr).contains("non-empty")
    );
    let snap_re = snap_with_fm(&restored, st_re, &restored_fm);
    assert_eq!(
        (&snap_re["snapshot_key"], &snap_re["fm_graph_key"]),
        (&snap_a["snapshot_key"], &snap_a["fm_graph_key"])
    );
    let empty_store = sc.path().join("empty_store");
    fs::create_dir_all(&empty_store).unwrap();
    assert!(
        !cas("verify", &["--store", s(&empty_store), "--snapshot", sk])
            .status
            .success()
            && !empty_store.join("fm-cas").exists()
    );
}

fn verify_corruption_and_tampering(sc: &ScratchDir, store: &Path, fm: &Path) {
    let csrc = sc.path().join("csrc");
    seed_rich_tree(&csrc, 1_750_000_020, 0, 0o644);
    write_sample_fm(fm);
    let snap = snap_with_fm(&csrc, store, fm);
    let (sk, fk) = (
        snap["snapshot_key"].as_str().unwrap().to_string(),
        snap["fm_graph_key"].as_str().unwrap().to_string(),
    );
    let mp = cas_path(
        store,
        &sk,
        "fm-cas/v1/snapshot/sha256/",
        "snapshots",
        ".json",
    );
    let mbytes = fs::read(&mp).unwrap();
    let mval: Value = serde_json::from_slice(&mbytes).unwrap();
    let find = |p: &str| {
        mval["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["path"] == p)
            .unwrap()
    };
    let lib_bk = find("src/lib.rs")["blob_key"].as_str().unwrap().to_string();
    let c0k = find("data/large_multi_chunk.bin")["chunks"][0]["chunk_key"]
        .as_str()
        .unwrap()
        .to_string();
    let verify = |extra: &[&str]| {
        let mut a = vec!["--store", s(store), "--snapshot", &sk];
        a.extend_from_slice(extra);
        cas("verify", &a)
    };

    let bp = cas_path(store, &lib_bk, "fm-cas/v1/blob/sha256/", "blobs", "");
    let orig_b = fs::read(&bp).unwrap();
    let mut bad_b = orig_b.clone();
    bad_b[0] ^= 0x01;
    fs::write(&bp, &bad_b).unwrap();
    assert!(String::from_utf8_lossy(&verify(&[]).stderr).contains(&lib_bk));
    let abort_dir = sc.path().join("aborted");
    assert!(
        !cas(
            "restore",
            &[
                "--store",
                s(store),
                "--snapshot",
                &sk,
                "--into",
                s(&abort_dir)
            ]
        )
        .status
        .success()
            && !abort_dir.exists()
    );
    fs::remove_file(&bp).unwrap();
    assert!(String::from_utf8_lossy(&verify(&[]).stderr).contains("missing object"));
    fs::write(&bp, &orig_b).unwrap();

    for (path, needle, idx) in [
        (
            cas_path(store, &c0k, "fm-cas/v1/chunk/sha256/", "chunks", ""),
            c0k.as_str(),
            512usize,
        ),
        (
            cas_path(store, &fk, "fm-cas/v1/fm-graph/sha256/", "graphs", ".json"),
            fk.as_str(),
            0,
        ),
    ] {
        let orig = fs::read(&path).unwrap();
        let mut mut_b = orig.clone();
        mut_b[idx] ^= 0x04;
        fs::write(&path, &mut_b).unwrap();
        assert!(String::from_utf8_lossy(&verify(&[]).stderr).contains(needle));
        fs::write(&path, &orig).unwrap();
    }

    let mut padded = mbytes.clone();
    padded.push(b' ');
    fs::write(&mp, &padded).unwrap();
    assert!(!verify(&[]).status.success());
    fs::write(&mp, &mbytes).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&verify(&["--json"]).stdout).unwrap()["verified"],
        true
    );
}

#[test]
fn duplicates_renames_corruption_tampering_and_security_matrix() {
    let sc = ScratchDir::new("matrix");
    let (src, store, fm) = (
        sc.path().join("src"),
        sc.path().join("store"),
        sc.path().join("fm.json"),
    );
    for (f, b) in [
        ("copy_one.txt", b"shared".as_slice()),
        ("copy_two.txt", b"shared"),
        ("before.txt", b"unique"),
    ] {
        write_file(&src.join(f), b, 0o644, 1_750_000_010, 0);
    }
    let s1 = cas_json("snapshot", &["--source", s(&src), "--store", s(&store)]);
    assert_eq!(
        (&s1["blobs_written"], &s1["blobs_deduplicated"]),
        (&json!(2), &json!(1))
    );
    let s1k = s1["snapshot_key"].as_str().unwrap().to_string();
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::rename(src.join("before.txt"), src.join("sub/after.txt")).unwrap();
    let s2 = cas_json(
        "snapshot",
        &["--source", s(&src), "--store", s(&store), "--parent", &s1k],
    );
    assert_eq!(
        (&s2["renamed_count"], &s2["blobs_written"]),
        (&json!(1), &json!(0))
    );
    let m2: Value = serde_json::from_slice(
        &fs::read(cas_path(
            &store,
            s2["snapshot_key"].as_str().unwrap(),
            "fm-cas/v1/snapshot/sha256/",
            "snapshots",
            ".json",
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        m2["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["path"] == "sub/after.txt")
            .unwrap()["renamed_from"],
        "before.txt"
    );
    verify_corruption_and_tampering(&sc, &store, &fm);

    #[cfg(unix)]
    {
        let esrc = sc.path().join("esrc");
        fs::create_dir_all(esrc.join("a/b")).unwrap();
        write_file(&esrc.join("ok.txt"), b"ok\n", 0o644, 1_750_000_060, 0);
        std::os::unix::fs::symlink("../..", esrc.join("a/b/jump")).unwrap();
        std::os::unix::fs::symlink("jump/../../etc/passwd", esrc.join("a/b/escape")).unwrap();
        let esnap = cas_json("snapshot", &["--source", s(&esrc), "--store", s(&store)]);
        let out_dir = sc.path().join("esc_out");
        let out = cas(
            "restore",
            &[
                "--store",
                s(&store),
                "--snapshot",
                esnap["snapshot_key"].as_str().unwrap(),
                "--into",
                s(&out_dir),
            ],
        );
        assert!(
            !out.status.success()
                && String::from_utf8_lossy(&out.stderr).contains("escapes restore root")
                && !out_dir.exists()
        );
    }
    let no_fm = sc.path().join("no_fm_out");
    assert!(
        !cas(
            "restore",
            &[
                "--store",
                s(&store),
                "--snapshot",
                &s1k,
                "--into",
                s(&no_fm),
                "--restore-fm",
                s(&sc.path().join("fm_out.json"))
            ]
        )
        .status
        .success()
            && !no_fm.exists()
    );
}

#[test]
fn rejects_inconsistent_fm_graphs_concurrent_snapshots_and_preserves_legacy_layout() {
    let sc = ScratchDir::new("fm-legacy");
    let (src, store) = (sc.path().join("src"), sc.path().join("store"));
    write_file(
        &src.join("app.rs"),
        b"fn main() {}\n",
        0o644,
        1_750_000_030,
        0,
    );
    let legacy = [
        ("postgres/hourly/spawn.dump.gpg", b"pg".as_slice()),
        ("bundles/full.tar.zst.gpg", b"b"),
        (".backup-sync-manifest.json", b"{}"),
    ];
    for (rel, body) in &legacy {
        let p = store.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, body).unwrap();
    }
    fs::create_dir_all(store.join("fm-cas/v1/staging")).unwrap();
    fs::write(store.join("fm-cas/v1/staging/.tmp-12345-0"), b"partial").unwrap();

    for (idx, bad) in [
        json!({"schema_version": "fm-cas/v1", "features": [{"id": "a", "title": "A", "files": [{"path": "app.rs"}]}], "relations": [{"from": "a", "to": "ghost", "kind": "depends_on"}]}),
        json!({"schema_version": "fm-cas/v1", "features": [{"id": "a", "title": "A", "parent_id": "b"}, {"id": "b", "title": "B", "parent_id": "a"}]}),
        json!({"schema_version": "fm-cas/v1", "features": [{"id": "a", "title": "A", "files": [{"path": "missing.rs"}]}]}),
    ].iter().enumerate() {
        let fp = sc.path().join(format!("bad_{idx}.json"));
        fs::write(&fp, serde_json::to_vec(bad).unwrap()).unwrap();
        assert!(!cas("snapshot", &["--source", s(&src), "--store", s(&store), "--fm-graph", s(&fp)]).status.success());
    }

    let handles: Vec<_> = (0..4u32).map(|w| {
        let (st, wsrc) = (store.clone(), sc.path().join(format!("w_{w}")));
        write_file(&wsrc.join("common.txt"), b"shared", 0o644, 1_750_000_040, 0);
        write_file(&wsrc.join(format!("only_{w}.txt")), format!("w{w}").as_bytes(), 0o644, 1_750_000_040, 0);
        thread::spawn(move || {
            let k = cas_json("snapshot", &["--source", s(&wsrc), "--store", s(&st)])["snapshot_key"].as_str().unwrap().to_string();
            assert_eq!(cas_json("verify", &["--store", s(&st), "--snapshot", &k])["verified"], true);
            k
        })
    }).collect();
    let keys: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let index: Value =
        serde_json::from_slice(&fs::read(store.join("fm-cas/v1/snapshots.json")).unwrap()).unwrap();
    let indexed: Vec<&str> = index["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["snapshot_key"].as_str())
        .collect();
    for k in &keys {
        assert!(indexed.contains(&k.as_str()));
    }
    for (rel, exp) in &legacy {
        assert_eq!(fs::read(store.join(rel)).unwrap().as_slice(), *exp);
    }
}
