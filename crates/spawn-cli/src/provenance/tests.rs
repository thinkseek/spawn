//! Provenance pure logic, data domain folding, PV4 durability rules, and PV4 landing hook matrix.

use spawn_postgres::provenance::ProvEntryClass;

use super::index::{
    Checkpoint, RawDiff, Repo, Trailers, base32, change_id, checkpoint_execution, classify,
    domain_of, edit_branch_key, edit_task_key, import_key, land_key, parse_commit, parse_header,
    parse_raw, stored_path, touches_any, trailers,
};
use super::{Target, path_and_line, target};

#[test]
fn git_walker_pure_contract_matrix() {
    use sha2::{Digest, Sha256};

    // RFC 4648 base32 + change_id B2 derivation + keys.
    for (inp, exp) in [
        ("", ""),
        ("f", "my"),
        ("fo", "mzxq"),
        ("foo", "mzxw6"),
        ("foob", "mzxw6yq"),
        ("fooba", "mzxw6ytb"),
        ("foobar", "mzxw6ytboi"),
    ] {
        assert_eq!(base32(inp.as_bytes()), exp);
    }
    let dom = domain_of("/srv/spawn.git");
    let key = edit_task_key(581);
    let mut bytes = b"spawn-change-v1\0".to_vec();
    bytes.extend_from_slice(dom.as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(key.as_bytes());
    let id = change_id(&dom, &key);
    assert_eq!(id, format!("c{}", &base32(&Sha256::digest(&bytes))[..26]));
    assert_ne!(id, change_id(&domain_of("/srv/other.git"), &key));
    assert_eq!(target(&id), Ok(Target::Change(id)));
    assert_eq!(
        (
            edit_branch_key("spawn/a", "x"),
            land_key(7, "x"),
            import_key("x")
        ),
        (
            "edit:branch:spawn/a:x".into(),
            "land:7:x".into(),
            "import:x".into()
        )
    );

    // Path quoting, checkpoint subject, trailers, raw diff, classify, commit, target, path_and_line, cat-file header.
    for (raw, want) in [
        (&b"src/main.rs"[..], "src/main.rs"),
        ("docs/中文.md".as_bytes(), "docs/中文.md"),
        (b"a b\\c", "a b\\c"),
        (b"a\nb", "\"a\\nb\""),
        (b"\"q", "\"\\\"q\""),
        (b"bad\xffb", "\"bad\\377b\""),
        (b"b\x07", "\"b\\007\""),
    ] {
        assert_eq!(stored_path(raw), want);
    }
    assert_eq!(
        checkpoint_execution("spawn checkpoint exec_12\n"),
        Some(Checkpoint {
            execution: Some("exec_12".into())
        })
    );
    assert_eq!(
        checkpoint_execution("spawn checkpoint\n\nSpawn-Large: aa"),
        Some(Checkpoint { execution: None })
    );
    for other in [
        "spawn: merge main abc into agent_a",
        "Land spawn checkpoint exec_1",
        "spawn checkpointed",
        "",
    ] {
        assert_eq!(checkpoint_execution(other), None);
    }
    let h = "a".repeat(40);
    assert_eq!(
        trailers(&format!(
            "T\n\n    Spawn-Task: 1\n\nSpawn-Task: 9\nSpawn-Head: {h}\n"
        )),
        Trailers {
            task: Some(9),
            head: Some(h.clone())
        }
    );
    assert_eq!(
        trailers(&format!("T\n\nSpawn-Task: 1\nSpawn-Head: {h}\n\nThe end.")),
        Trailers::default()
    );
    assert_eq!(
        trailers("T\n\nSpawn-Task: 4\nSpawn-Head: abc"),
        Trailers {
            task: Some(4),
            head: None
        }
    );

    let (z, b) = ("0".repeat(40), "b".repeat(40));
    let diffs = parse_raw(format!(":000000 100644 {z} {h} A\0new file\0:100644 100755 {h} {h} M\0bin/run\0:100644 000000 {b} {z} D\0gone\n\0").as_bytes()).expect("raw");
    assert_eq!(
        (
            diffs.len(),
            diffs[0].old.as_deref(),
            diffs[1].new_mode.as_str(),
            diffs[2].new.as_deref()
        ),
        (3, None, "100755", None)
    );
    assert!(parse_raw(b"nonsense\0x\0").is_err() && parse_raw(b"").expect("e").is_empty());
}

#[test]
fn git_walker_classify_commit_and_overlap_contract() {
    let h = "a".repeat(40);
    let mk = |p: &str, m0: &str, m1: &str, o: &str, n: &str| RawDiff {
        path: p.into(),
        old_mode: m0.into(),
        new_mode: m1.into(),
        old: Some(o.into()),
        new: Some(n.into()),
    };
    assert_eq!(
        classify(&mk("src/a.rs", "100644", "100644", "1", "2"), None),
        ProvEntryClass::Content
    );
    assert_eq!(
        classify(&mk("bin/run", "100644", "100755", "1", "1"), None),
        ProvEntryClass::Mechanical
    );
    for g in [
        "Cargo.lock",
        "crates/x/Cargo.lock",
        "docs/feature-map/registry.json",
    ] {
        assert_eq!(
            classify(&mk(g, "100644", "100644", "1", "2"), None),
            ProvEntryClass::Generated
        );
        assert_eq!(
            classify(&mk(g, "100644", "100644", "1", "2"), Some("content")),
            ProvEntryClass::Content
        );
    }
    assert_eq!(
        classify(
            &mk("docs/Cargo.lock.md", "100644", "100644", "1", "2"),
            None
        ),
        ProvEntryClass::Content
    );
    assert_eq!(
        classify(
            &mk("src/a.rs", "100644", "100644", "1", "2"),
            Some("generated")
        ),
        ProvEntryClass::Generated
    );
    assert_eq!(
        classify(
            &mk("src/a.rs", "100644", "100644", "1", "2"),
            Some("mechanical")
        ),
        ProvEntryClass::Mechanical
    );

    let c = parse_commit("cccc", b"tree 1111\nparent aaaa\nparent bbbb\nauthor A <a@x> 1700000000 +0000\ncommitter C <c@x> 1700000123 +0200\n\nSub\n").expect("c");
    assert_eq!(
        (c.parents, c.tree.as_str(), c.at_ms),
        (
            vec!["aaaa".into(), "bbbb".into()],
            "1111",
            1_700_000_123_000
        )
    );
    assert!(parse_commit("d", b"parent a\n\nx").is_err());
    assert_eq!(
        (target("581"), target(&"A".repeat(40))),
        (Ok(Target::Task(581)), Ok(Target::Commit(h.clone())))
    );
    for bad in ["", "abc1234", "c0000", "1234567890123456789", "task 3"] {
        assert!(target(bad).is_err());
    }
    assert_eq!(
        (path_and_line("src/a.rs:12"), path_and_line("odd:name.rs")),
        (
            Ok(("src/a.rs".into(), Some(12))),
            Ok(("odd:name.rs".into(), None))
        )
    );
    assert!(path_and_line("src/a.rs:0").is_err());
    assert_eq!(
        parse_header(&format!("{h} tree 123\n")),
        Ok(Some((h.clone(), "tree".into(), 123)))
    );
    for miss in [
        format!("{h}:a dir with spaces missing\n"),
        "abc ambiguous\n".into(),
    ] {
        assert_eq!(parse_header(&miss), Ok(None));
    }
    for bad in ["", "nonsense\n", "oid blob notasize\n"] {
        assert!(parse_header(bad).is_err());
    }
}

#[test]
fn git_walker_path_overlap_contract() {
    // Folded/unfolded path overlap (`touches_any`).
    for (a, b, want) in [
        (&["src/a.rs"][..], &["src/a.rs"][..], true),
        (&["src/a.rs"], &["src/b.rs"], false),
        (&["src/a.rs"], &["src"], true),
        (&["src"], &["src/deep/a.rs"], true),
        (&["src"], &["src"], true),
        (&["src"], &["srcx/a.rs"], false),
        (&["README.md"], &["docs/README.md"], false),
    ] {
        assert_eq!(touches_any(a.iter().copied(), b), want);
    }
    assert!(!touches_any(std::iter::empty(), &["src"]));
}

#[test]
fn missing_top_level_dir_with_spaces_is_absent_in_live_repo() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let dir = std::env::temp_dir().join(format!(
        "spawn-prov-subtree-{}-{nanos:x}",
        std::process::id()
    ));
    std::fs::create_dir_all(dir.join("has space")).expect("mk");
    let res = std::panic::catch_unwind(|| {
        let git = |args: &[&str]| {
            let o = spawn_host::test_git_command()
                .arg("-C")
                .arg(&dir)
                .args(args)
                .output()
                .expect("git");
            assert!(o.status.success());
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("has space/x"), "x\n").expect("w");
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "one"]);
        let commit = git(&["rev-parse", "HEAD"]);
        let mut repo = Repo::open(&dir.join(".git").display().to_string()).expect("repo");
        assert!(repo.subtree(&commit, "has space").expect("q").is_some());
        assert_eq!(repo.subtree(&commit, "no such dir").expect("q"), None);
        assert_eq!(repo.subtree(&commit, "has space/x").expect("q"), None);
        assert!(repo.subtree(&commit, "has space").expect("q").is_some());
    });
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(p) = res {
        std::panic::resume_unwind(p);
    }
}

mod data_domain {
    use super::super::data::{
        ROOT_PATH, change_id_of, check_ref, diff, domain_of, entries, parse_digest, snapshot_args,
    };
    use super::super::index::{FOLD_OVER, change_id};
    use super::super::{Target, target};
    use spawn_cas::{Manifest, ManifestEntry, sha256_of};
    use spawn_postgres::provenance::ProvEntryClass;

    fn manifest(files: &[(&str, &str)]) -> Manifest {
        Manifest::from_entries(
            files
                .iter()
                .map(|(p, t)| ManifestEntry {
                    path: p.as_bytes().to_vec(),
                    digest: sha256_of(t.as_bytes()),
                    size: Some(t.len() as u64),
                })
                .collect(),
        )
        .expect("m")
    }

    #[test]
    fn data_domain_identity_args_diff_and_folding_matrix() {
        assert_eq!(
            (domain_of("clean"), change_id_of("clean")),
            ("data:clean".into(), change_id("data:clean", "data:clean"))
        );
        assert_eq!(
            target("data:clean"),
            Ok(Target::Change(change_id_of("clean")))
        );
        for ok in ["clean", "merge-3", "shards_v2.1", "_x"] {
            check_ref(ok).expect(ok);
        }
        let hex = "ab".repeat(32);
        for bad in ["", "-x", "a:b", "a/b", "../x", hex.as_str()] {
            assert!(check_ref(bad).is_err());
        }
        assert!(
            parse_digest(&hex).expect_err("u").contains("unprefixed")
                && target(&hex).expect_err("u").contains("unprefixed")
        );
        let snap = format!("sha256:{hex}");
        assert_eq!(
            (target(&snap), parse_digest(&snap).expect("p").to_string()),
            (Ok(Target::Snapshot(snap.clone())), snap)
        );
        assert!(target("md5:abc").is_err());

        let ws = |l: &[&str]| l.iter().map(ToString::to_string).collect::<Vec<_>>();
        let args = snapshot_args(&ws(&[
            "data/clean",
            "--ref",
            "clean",
            "--input",
            "raw",
            "--input",
            "sha256:00",
            "--code",
            "abc",
            "--config",
            "a.toml",
            "--task",
            "7",
            "--digest-only",
        ]))
        .expect("args");
        assert_eq!(
            (
                args.dir.as_str(),
                args.name.as_str(),
                args.inputs.len(),
                args.task,
                args.digest_only
            ),
            ("data/clean", "clean", 2, Some(7), true)
        );
        for bad in [
            &["d"][..],
            &["--ref", "x"],
            &["a", "b", "--ref", "x"],
            &["a", "--ref", "x", "--bogus", "1"],
        ] {
            assert!(snapshot_args(&ws(bad)).is_err());
        }
    }

    #[test]
    fn data_domain_diff_and_folding_contract() {
        let (b, a) = (
            manifest(&[("a", "1"), ("b", "2"), ("d/x", "3")]),
            manifest(&[("a", "1"), ("c", "4"), ("d/x", "5")]),
        );
        let d = diff(&b, &a);
        assert_eq!(
            d.iter().map(|x| x.path.as_slice()).collect::<Vec<_>>(),
            [&b"b"[..], b"c", b"d/x"]
        );
        assert!(
            entries(&b, &a, Some(9))
                .iter()
                .all(|r| r.origin == Some(9) && r.class == ProvEntryClass::Content)
                && diff(&a, &a).is_empty()
        );

        let names: Vec<_> = (0..=FOLD_OVER)
            .map(|n| {
                (
                    format!("{}/{n}", if n % 2 == 0 { "even" } else { "odd" }),
                    n.to_string(),
                )
            })
            .collect();
        let mut files: Vec<_> = names
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect();
        files.push(("top", "t"));
        let big = manifest(&files);
        let rows = entries(&Manifest::default(), &big, None);
        assert_eq!(
            rows.iter()
                .map(|r| (r.path.as_str(), r.class))
                .collect::<Vec<_>>(),
            [
                ("even", ProvEntryClass::Tree),
                ("odd", ProvEntryClass::Tree),
                ("top", ProvEntryClass::Content)
            ]
        );
        assert_eq!(
            rows[0].after.as_deref(),
            Some(big.subtree(b"even").digest().to_string().as_str())
        );

        let flat_s: Vec<_> = (0..FOLD_OVER + 5).map(|n| format!("f{n:05}")).collect();
        let flat = manifest(
            &flat_s
                .iter()
                .map(|n| (n.as_str(), n.as_str()))
                .collect::<Vec<_>>(),
        );
        let fr = entries(&Manifest::default(), &flat, Some(3));
        assert_eq!(
            (fr.len(), fr[0].path.as_str(), fr[0].class, fr[0].origin),
            (1, ROOT_PATH, ProvEntryClass::Tree, Some(3))
        );
        assert_eq!(entries(&flat, &Manifest::default(), None)[0].after, None);

        let deep_s: Vec<_> = (0..FOLD_OVER + 5).map(|n| format!("d{n:05}/x")).collect();
        let deep = manifest(
            &deep_s
                .iter()
                .map(|n| (n.as_str(), n.as_str()))
                .collect::<Vec<_>>(),
        );
        let dr = entries(&Manifest::default(), &deep, None);
        assert!(
            dr.len() <= FOLD_OVER && dr[0].path == ROOT_PATH && dr[0].class == ProvEntryClass::Tree
        );
    }
}

mod pv4 {
    use super::super::durability::{Input, Window, tally, text};
    use super::super::index::{Directive, DirectiveKind, SupersedeReason, directives};
    use serde_json::{Value, json};
    use spawn_postgres::provenance::{
        ProvAttributionSource, ProvBoundary, ProvChangeKind, ProvChangeRecord, ProvEdgeKind,
        ProvEdgeRecord, ProvEntryClass, ProvEntryRecord, ProvSupersedes,
    };

    fn ch(
        id: i64,
        kind: ProvChangeKind,
        task: Option<i64>,
        preset: Option<&str>,
    ) -> ProvChangeRecord {
        ProvChangeRecord {
            id,
            change_id: format!("c{id}"),
            rev: 1,
            kind,
            domain: "git:/srv/durability.git".into(),
            agent_id: format!("agent_{}", task.unwrap_or(0)),
            execution_id: None,
            task_id: task,
            preset_id: preset.map(str::to_string),
            model_label: None,
            transcript_ref: None,
            attributed: ProvAttributionSource::Host,
            base: "git1:b".into(),
            result: format!("git1:{id}"),
            boundary: if kind == ProvChangeKind::Land {
                ProvBoundary::Land
            } else {
                ProvBoundary::Checkpoint
            },
            at_ms: id * 1000,
        }
    }
    fn land(id: i64, t: i64, p: &str) -> ProvChangeRecord {
        ch(id, ProvChangeKind::Land, Some(t), Some(p))
    }
    fn ent(change: i64, path: &str, origin: Option<i64>) -> ProvEntryRecord {
        ProvEntryRecord {
            change,
            path: path.into(),
            before: None,
            after: Some(format!("git1:{change}{path}")),
            size: Some(1),
            class: ProvEntryClass::Content,
            origin,
        }
    }
    fn edge(id: i64, src: &ProvChangeRecord, detail: Value) -> ProvSupersedes {
        ProvSupersedes {
            edge: ProvEdgeRecord {
                id,
                kind: ProvEdgeKind::Supersedes,
                src: src.id,
                dst: "c0".into(),
                detail,
                at_ms: src.at_ms,
            },
            src: src.clone(),
        }
    }
    fn defect(t: i64, ev: &str) -> Value {
        json!({"reason":"defect","evidence":ev,"target_task":t})
    }
    fn row<'a>(r: &'a Value, p: &str) -> &'a Value {
        r["presets"]
            .as_array()
            .expect("p")
            .iter()
            .find(|x| x["preset_id"] == p)
            .expect("row")
    }

    #[test]
    fn directives_and_durability_scoring_window_and_origin_matrix() {
        let brief = "Reverts: task 11\n- fixes: task #12.\n* SUPERSEDES:  TASK 13 (Refactor)\nsupersedes: task 14 (planned)\nsupersedes: task 15 (requirement)\nsupersedes: task 16 (format)\nreverts: task 11\nsupersedes: task 17\nsupersedes: task 18 (defect)\nThe worker said `reverts: task 19`.\nreverts: task 20 and 21\nfixes: task 0\nfixes: task 22x\n> reverts: task 25\n";
        assert_eq!(
            directives(brief),
            [
                Directive {
                    kind: DirectiveKind::Reverts,
                    task: 11
                },
                Directive {
                    kind: DirectiveKind::Fixes,
                    task: 12
                },
                Directive {
                    kind: DirectiveKind::Supersedes(SupersedeReason::Refactor),
                    task: 13
                },
                Directive {
                    kind: DirectiveKind::Supersedes(SupersedeReason::Planned),
                    task: 14
                },
                Directive {
                    kind: DirectiveKind::Supersedes(SupersedeReason::Requirement),
                    task: 15
                },
                Directive {
                    kind: DirectiveKind::Supersedes(SupersedeReason::Format),
                    task: 16
                },
            ]
        );
        assert!(directives("").is_empty() && directives("reverts: task").is_empty());

        // Scoring rules 1-4 & 6.
        let (l11, l12, l13, l20, l21, l22) = (
            land(1, 11, "opus"),
            land(2, 12, "sonnet"),
            land(3, 13, "sonnet"),
            land(4, 20, "opus"),
            land(5, 21, "haiku"),
            land(6, 22, "haiku"),
        );
        let mut inp = Input {
            lands: vec![l11, l12, l13, l20.clone(), l21.clone(), l22.clone()],
            ..Input::default()
        };
        inp.entries
            .insert(1, vec![ent(1, "a.rs", None), ent(1, "b.rs", None)]);
        inp.entries.insert(2, vec![ent(2, "c.rs", None)]);
        inp.entries.insert(3, vec![ent(3, "d.rs", None)]);
        inp.supersedes = vec![
            edge(1, &l20, defect(11, "level1_revert")),
            edge(2, &l21, defect(11, "level1_revert")),
            edge(3, &l22, defect(11, "level2_bisect")),
            edge(4, &l20, defect(12, "level2_bisect")),
            edge(5, &l21, defect(12, "dispatcher_fixes")),
            edge(6, &l20, defect(13, "dispatcher_fixes")),
            edge(
                7,
                &l21,
                json!({"reason":"refactor","evidence":"dispatcher_supersedes","target_task":13}),
            ),
            edge(8, &l22, defect(13, "unverified_revert")),
            edge(9, &l22, defect(22, "level1_revert")),
        ];
        let rep = tally(&inp, Window::default());
        assert_eq!(
            (
                &rep["shadow"],
                &rep["not_scored"],
                rep["defects"].as_array().map(Vec::len)
            ),
            (
                &json!(true),
                &json!({"refactor":1,"unverified_revert":1,"same_task":1}),
                Some(4)
            )
        );
        assert_eq!(
            (
                &row(&rep, "opus")["confirmed_defects"],
                &row(&rep, "opus")["reverted_tasks"],
                &row(&rep, "sonnet")["fixes_reported"],
                &row(&rep, "haiku")["confirmed_defects"]
            ),
            (&json!(1), &json!(1), &json!(2), &json!(0))
        );
        assert!(text(&rep).contains("shadow only"));
    }

    #[test]
    fn durability_window_and_origin_contract() {
        // Window: 50 landings or 14 days, whichever ends first.
        let mut lands: Vec<_> = (1..=60)
            .map(|i| {
                land(
                    i,
                    if i == 1 { 11 } else { 100 + i },
                    if i == 1 { "opus" } else { "other" },
                )
            })
            .collect();
        lands[2].at_ms = lands[0].at_ms + 15 * 86_400_000;
        let late = lands[2].clone();
        let mut win = Input {
            lands: lands.clone(),
            ..Input::default()
        };
        win.entries.insert(1, vec![ent(1, "a.rs", None)]);
        win.supersedes = vec![
            edge(1, &lands[51], defect(11, "level1_revert")),
            edge(2, &late, defect(11, "level1_revert")),
        ];
        assert_eq!(
            tally(&win, Window::default())["not_scored"],
            json!({"out_of_window": 2})
        );
        win.supersedes = vec![edge(1, &lands[50], defect(11, "level1_revert"))];
        assert_eq!(
            row(&tally(&win, Window::default()), "opus")["confirmed_defects"],
            1
        );
        assert_eq!(
            row(
                &tally(
                    &win,
                    Window {
                        landings: 10,
                        days: 14
                    }
                ),
                "opus"
            )["confirmed_defects"],
            0
        );
        win.supersedes = vec![edge(2, &late, defect(11, "level1_revert"))];
        assert_eq!(
            row(
                &tally(
                    &win,
                    Window {
                        landings: 50,
                        days: 20
                    }
                ),
                "opus"
            )["confirmed_defects"],
            1
        );

        // Rule 5: composed landing charges single origin task, or unattributed if mixed/orphan.
        let (e31, e32, en) = (
            ch(10, ProvChangeKind::Edit, Some(31), Some("sonnet")),
            ch(11, ProvChangeKind::Edit, Some(32), Some("haiku")),
            ch(12, ProvChangeKind::Edit, None, None),
        );
        let fixer = land(23, 40, "opus");
        let mut comp = Input {
            lands: vec![
                land(20, 30, "opus"),
                land(21, 33, "opus"),
                land(22, 34, "opus"),
                fixer.clone(),
            ],
            ..Input::default()
        };
        for c in [e31, e32, en] {
            comp.origins.insert(c.id, c);
        }
        comp.entries.insert(20, vec![ent(20, "x.rs", Some(10))]);
        comp.entries.insert(
            21,
            vec![ent(21, "x.rs", Some(10)), ent(21, "y.rs", Some(11))],
        );
        comp.entries.insert(22, vec![ent(22, "z.rs", Some(12))]);
        comp.supersedes = vec![
            edge(1, &fixer, defect(30, "level1_revert")),
            edge(2, &fixer, defect(33, "level1_revert")),
            edge(3, &fixer, defect(34, "level2_bisect")),
        ];
        let cr = tally(&comp, Window::default());
        assert_eq!(
            (
                &cr["unattributed"],
                &cr["defects"][0]["charged_task"],
                &row(&cr, "sonnet")["confirmed_defects"],
                &row(&cr, "opus")["confirmed_defects"]
            ),
            (&json!(2), &json!(31), &json!(1), &json!(0))
        );
    }
}

mod pv4_hook {
    use super::super::index::{self, Repo};
    use super::super::{Landed, mirror_root, record_land};
    use postgres::{Client, NoTls};
    use serde_json::{Value, json};
    use spawn_postgres::testing::TestSchema;
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;

    fn git(dir: &Path, clock: i64, args: &[&str]) -> String {
        let date = format!("{clock} +0000");
        let o = spawn_host::test_git_command()
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("git");
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn seed_pg(s: &TestSchema) -> Client {
        let mut c = Client::connect(s.url(), NoTls).expect("pg");
        c.batch_execute(&format!(
            "set search_path to {};
             insert into mission_missions (id, text, origin, created_at_ms, updated_at_ms) overriding system value values (1, 'prov', 'human', 0, 0);
             insert into mission_tasks (id, mission_id, kind, agent_id, session_id, brief, created_by, created_at_ms, updated_at_ms) overriding system value
             values (11, 1, 'ephemeral', 'agent_a', 'session_a', 'a', 'human', 1000, 1000), (12, 1, 'ephemeral', 'agent_b', 'session_b', 'b', 'human', 1000, 1000);",
            s.name()
        )).expect("facts");
        c.execute("insert into spawn_events (agent_id, session_id, source, kind, session_seq, recorded_at_ms) values ('spawn_supervisor', 'session_control', 'control', $1, 1, 1000)",
            &[&json!({"name":"control.recorded","detail":{"record":{"type":"task.assigned","id":12,"brief":"Undo 11\n\nreverts: task 11\nfixes: task 11"}}})]).expect("ev");
        c
    }

    fn canonical(c: &mut Client) -> BTreeMap<String, Value> {
        let names: HashMap<i64, String> = c
            .query("select id, change_id || '#' || rev from prov_changes", &[])
            .expect("q")
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        c.query(
            "select change_id || '#' || rev, spawn_prov_canonical(id) from prov_changes",
            &[],
        )
        .expect("q")
        .iter()
        .map(|r| {
            let mut v: Value = r.get(1);
            for e in v["entries"].as_array_mut().into_iter().flatten() {
                if let Some(o) = e["origin"].as_i64() {
                    e["origin"] = json!(names[&o]);
                }
            }
            (r.get(0), v)
        })
        .collect()
    }

    fn build_pv4_repo(
        scratch: &Path,
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        String,
        String,
        usize,
    ) {
        let work = scratch.join("work");
        std::fs::create_dir_all(&work).expect("mk");
        let mut clk = 1_700_000_000;
        let mut tick = || {
            clk += 1;
            clk
        };
        let land = |w: &Path, c: i64, t: i64, br: &str| {
            let h = git(w, c, &["rev-parse", br]);
            git(
                w,
                c,
                &[
                    "merge",
                    "-q",
                    "--no-ff",
                    "-m",
                    &format!("Task {t}\n\nreverts: task 11\n\nSpawn-Task: {t}\nSpawn-Head: {h}\n"),
                    br,
                ],
            );
            git(w, c, &["rev-parse", "HEAD"])
        };
        git(&work, tick(), &["init", "-q", "-b", "main"]);
        std::fs::write(work.join("a.rs"), "one\n").expect("w");
        git(&work, tick(), &["add", "-A"]);
        git(&work, tick(), &["commit", "-qm", "Initial import"]);
        git(&work, tick(), &["checkout", "-q", "-b", "agent_a"]);
        std::fs::write(work.join("a.rs"), "one\nbad\n").expect("w");
        git(
            &work,
            tick(),
            &["commit", "-qam", "spawn checkpoint exec_a"],
        );
        git(&work, tick(), &["checkout", "-q", "main"]);
        let l11 = land(&work, tick(), 11, "agent_a");
        git(&work, tick(), &["checkout", "-q", "-b", "agent_b"]);
        std::fs::write(work.join("a.rs"), "one\n").expect("w");
        git(
            &work,
            tick(),
            &["commit", "-qam", "spawn checkpoint exec_b"],
        );
        git(&work, tick(), &["checkout", "-q", "main"]);
        let l12 = land(&work, tick(), 12, "agent_b");

        let (root, mirror) = (scratch.join("root"), scratch.join("root/.sources/prov.git"));
        std::fs::create_dir_all(root.join(".sources")).expect("mk");
        git(
            scratch,
            tick(),
            &[
                "clone",
                "-q",
                "--bare",
                &work.display().to_string(),
                &mirror.display().to_string(),
            ],
        );
        assert_eq!(
            (mirror_root(&mirror), mirror_root(&work)),
            (Some(root.as_path()), None)
        );
        git(&mirror, tick(), &["update-ref", "refs/heads/main", &l11]);
        let big = b"a large file's bytes";
        let digest = format!(
            "sha256:{}",
            spawn_cas::sha256_reader(&mut &big[..]).expect("h").hex()
        );
        std::fs::create_dir_all(root.join(".oversized")).expect("mk");
        std::fs::write(
            root.join(".oversized/agent_b"),
            format!("untold\0{} {digest}\0model.bin\0", big.len()),
        )
        .expect("w");
        (root, mirror, l12, digest, big.len())
    }

    #[test]
    fn pv4_hook_matches_indexer_for_supersedes_and_oversized() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let scratch =
            std::env::temp_dir().join(format!("spawn-prov-pv4-{}-{nanos:x}", std::process::id()));
        let res = std::panic::catch_unwind(|| {
            let (root, mirror, l12, digest, big_len) = build_pv4_repo(&scratch);
            let (src, hooked, indexed) = (
                "/srv/prov-pv4-hook.git",
                TestSchema::new("prov_pv4_hook"),
                TestSchema::new("prov_pv4_indexed"),
            );
            let (hs, is, mut hc, mut ic) = (
                hooked.store(),
                indexed.store(),
                seed_pg(&hooked),
                seed_pg(&indexed),
            );
            let dom = index::domain_of(src);
            index::index(
                &hs,
                &mut Repo::open(&mirror.display().to_string()).expect("r"),
                &dom,
            )
            .expect("idx1");
            git(
                &mirror,
                1_700_000_099,
                &["update-ref", "refs/heads/main", &l12],
            );
            assert!(matches!(
                record_land(&hs, &mirror, src, &l12),
                Ok(Landed::Recorded(_))
            ));
            let mut r = Repo::open(&mirror.display().to_string()).expect("r");
            index::index_with(&is, &mut r, &dom, Some(&root)).expect("idx2");
            let rows = canonical(&mut hc);
            assert_eq!(rows, canonical(&mut ic));
            assert_eq!(
                index::index_with(&hs, &mut r, &dom, Some(&root))
                    .expect("again")
                    .recorded(),
                0
            );

            let l12_row = rows
                .values()
                .find(|v| v["change"]["kind"] == "land" && v["change"]["task_id"] == 12)
                .expect("l12");
            let sup: Vec<_> = l12_row["edges"]
                .as_array()
                .expect("e")
                .iter()
                .filter(|e| e["kind"] == "supersedes")
                .map(|e| &e["detail"])
                .collect();
            assert_eq!(
                sup,
                [
                    &json!({"reason":"defect","evidence":"dispatcher_fixes","target_task":11}),
                    &json!({"reason":"defect","evidence":"level1_revert","target_task":11})
                ]
            );
            let model = l12_row["entries"]
                .as_array()
                .expect("e")
                .iter()
                .find(|e| e["path"] == "model.bin")
                .expect("m");
            assert_eq!(
                (&model["after"], &model["size"], &model["before"]),
                (&json!(digest), &json!(big_len), &Value::Null)
            );
        });
        let _ = std::fs::remove_dir_all(&scratch);
        if let Err(p) = res {
            std::panic::resume_unwind(p);
        }
    }
}
