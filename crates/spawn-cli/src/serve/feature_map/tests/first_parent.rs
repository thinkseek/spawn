#![cfg(test)]

use std::path::Path;

use serde_json::{Value, json};

use super::{
    FirstParentCommit, GatedFileLanding, GatedLandingWindow, applied_gated_windows,
    attribute_gated_file_landings, cached_file_landings, first_parent_log, owner_file_landings_of,
    parse_first_parent_log, source_file_landings,
};

/// One first-parent log attributes each path to the newest applied gated
/// landing whose `(from..to]` window holds a commit that touched it: a
/// multi-commit stack credits every commit in it, `from` and older
/// commits belong to older windows, and a window whose `from` is not in
/// the log credits only its `to`.
#[test]
fn a_first_parent_log_attributes_files_to_their_landing_windows() {
    let log = parse_first_parent_log(
        "COMMIT c6\n\nweb/src/app.ts\n\
         COMMIT c5\n\ncrates/a/src/lib.rs\nREADME.md\n\
         COMMIT c4\n\ncrates/b/src/lib.rs\n\
         COMMIT c3\n\ncrates/a/src/lib.rs\ncrates/c/src/lib.rs\n\
         COMMIT c2\n\ncrates/d/src/lib.rs\n\
         COMMIT c1\n\ncrates/e/src/lib.rs\n\
         COMMIT c0\n\ncrates/never/src/lib.rs\n",
    );
    assert_eq!(log.len(), 7);
    assert_eq!(
        log[1],
        FirstParentCommit {
            commit: "c5".to_string(),
            paths: vec!["crates/a/src/lib.rs".to_string(), "README.md".to_string()],
        }
    );
    let pushes = json!([
        // Newest: a three-commit stack c3..c5 on top of c2.
        {"state": "applied", "gated": true, "request": 31, "reason": "stack",
         "outcome": {"type": "source.moved", "from": "c2", "to": "c5", "event_id": 32,
                     "at_ms": 3000, "request": 31}},
        // Refused, pending and ungated pushes are not gated landings.
        {"state": "refused", "gated": true, "request": 41,
         "outcome": {"type": "source.push_refused", "event_id": 42, "at_ms": 4000}},
        {"state": "pending", "gated": true, "request": 51, "outcome": null},
        {"state": "applied", "gated": false, "request": 61,
         "outcome": {"type": "source.moved", "from": "c5", "to": "c6", "event_id": 62,
                     "at_ms": 6000}},
        // Older: c1..c2 on top of c0.
        {"state": "applied", "gated": true, "request": 21, "reason": null,
         "outcome": {"type": "source.moved", "from": "c0", "to": "c2", "event_id": 22,
                     "at_ms": 2000}},
        // A window whose `from` was rewritten away: only its `to`.
        {"state": "applied", "gated": true, "request": 11,
         "outcome": {"type": "source.moved", "from": "gone", "to": "c1", "event_id": 12,
                     "at_ms": 1000}},
    ]);
    let windows = applied_gated_windows(&pushes);
    assert_eq!(
        windows
            .iter()
            .map(|window| window.landing.event)
            .collect::<Vec<_>>(),
        vec![32, 22, 12],
        "applied gated landings only, newest first"
    );
    assert_eq!(
        windows[0],
        GatedLandingWindow {
            from: "c2".to_string(),
            to: "c5".to_string(),
            landing: GatedFileLanding {
                event: 32,
                at_ms: 3000,
                commit: "c5".to_string(),
                request: Some(31),
                reason: Some("stack".to_string()),
            },
        }
    );
    let landings = attribute_gated_file_landings(&log, &windows);
    let credited = |path: &str| {
        landings
            .get(path)
            .map(|landing| (landing.event, landing.commit.as_str()))
    };
    // Every commit of the stack is credited to its landing, a path
    // touched twice in it by its newest commit.
    assert_eq!(credited("crates/a/src/lib.rs"), Some((32, "c5")));
    assert_eq!(credited("README.md"), Some((32, "c5")));
    assert_eq!(credited("crates/b/src/lib.rs"), Some((32, "c4")));
    assert_eq!(credited("crates/c/src/lib.rs"), Some((32, "c3")));
    // `from` (c2) belongs to the older window, with c1.
    assert_eq!(credited("crates/d/src/lib.rs"), Some((22, "c2")));
    assert_eq!(credited("crates/e/src/lib.rs"), Some((22, "c1")));
    assert_eq!(landings["crates/d/src/lib.rs"].request, Some(21));
    assert_eq!(landings["crates/d/src/lib.rs"].reason, None);
    // The ungated push's commit and the never-landed ancestor are
    // nobody's gated landing.
    assert_eq!(credited("web/src/app.ts"), None);
    assert_eq!(credited("crates/never/src/lib.rs"), None);
    assert_eq!(landings.len(), 6);

    // Only the window whose `from` is gone: its `to` alone, never the
    // ancestors below it.
    let alone = attribute_gated_file_landings(&log, &windows[2..]);
    assert_eq!(
        alone.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["crates/e/src/lib.rs"]
    );
    // A window whose `to` is not in the log credits nothing.
    let missing = attribute_gated_file_landings(&log[..2], &windows[1..2]);
    assert!(missing.is_empty());
}

/// A commit in the work tree of [`bare_repository_with_a_merge`]
/// writing `files`, and its id.
fn commit_in(work: &Path, message: &str, files: &[&str]) -> String {
    use crate::sources::test_git as git;
    let work_path = work.to_string_lossy().to_string();
    for file in files {
        let path = work.join(file);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("parent");
        std::fs::write(&path, format!("{message}\n")).expect("write");
    }
    git(&["-C", &work_path, "add", "-A"]).expect("add");
    git(&["-C", &work_path, "commit", "-qm", message]).expect("commit");
    git(&["-C", &work_path, "rev-parse", "HEAD"]).expect("rev-parse")
}

/// A temporary bare repository cloned from a work tree whose main is:
/// `first` (two files), `second` (one file), and `merge`, a `--no-ff`
/// merge of a side branch whose one commit `side` adds `web/src/d.ts`.
/// Answers the temporary root, the work tree, the bare repository and
/// `[first, second, side, merge]`.
fn bare_repository_with_a_merge(
    name: &str,
) -> (std::path::PathBuf, std::path::PathBuf, String, [String; 4]) {
    use crate::sources::test_git as git;
    let root =
        std::env::temp_dir().join(format!("spawn-feature-map-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("work directory");
    let work_path = work.to_string_lossy().to_string();
    git(&["init", "-q", "--initial-branch=main", &work_path]).expect("init");
    let first = commit_in(
        &work,
        "first",
        &["crates/a/src/lib.rs", "crates/b/src/lib.rs"],
    );
    let second = commit_in(&work, "second", &["crates/c/src/lib.rs"]);
    git(&["-C", &work_path, "checkout", "-q", "-b", "side"]).expect("side");
    let side = commit_in(&work, "side", &["web/src/d.ts"]);
    git(&["-C", &work_path, "checkout", "-q", "main"]).expect("main");
    git(&[
        "-C",
        &work_path,
        "merge",
        "-q",
        "--no-ff",
        "-m",
        "merge side",
        "side",
    ])
    .expect("merge");
    let merge = git(&["-C", &work_path, "rev-parse", "HEAD"]).expect("merge commit");
    let source = root.join("source.git").to_string_lossy().to_string();
    git(&["clone", "-q", "--bare", &work_path, &source]).expect("bare clone");
    (root, work, source, [first, second, side, merge])
}

/// The `source_pushes` answer of one applied gated landing `from..to`.
fn gated_landing(from: &str, to: &str, event: i64, at_ms: i64) -> Value {
    json!({"state": "applied", "gated": true, "request": event - 1, "reason": "stack",
           "outcome": {"type": "source.moved", "from": from, "to": to,
                       "event_id": event, "at_ms": at_ms, "request": event - 1}})
}

/// The path's landing event and commit, if one is credited.
fn credited_in(
    landings: &std::collections::BTreeMap<String, GatedFileLanding>,
    path: &str,
) -> Option<(i64, String)> {
    landings
        .get(path)
        .map(|landing| (landing.event, landing.commit.clone()))
}

/// The exact first-parent `git log` over a real bare repository lists a
/// `--no-ff` merge's files against its first parent and never the side
/// commit, and the store-shaped answer maps a commit plus a merge in one
/// `(from..to]` window onto each mission with a mapping and a local
/// source, reading that source once, and caches the attribution.
#[test]
fn a_real_first_parent_log_maps_a_merge_window_onto_the_missions() {
    let (root, _work, source, [first, second, side, merge]) =
        bare_repository_with_a_merge("owner-landings-map");
    let log = first_parent_log(&source, &merge).expect("git log runs");
    assert_eq!(
        log.iter()
            .map(|entry| entry.commit.as_str())
            .collect::<Vec<_>>(),
        vec![merge.as_str(), second.as_str(), first.as_str()],
        "the side commit is not on the first-parent chain"
    );
    assert_eq!(log[0].paths, vec!["web/src/d.ts".to_string()]);
    assert_eq!(log[1].paths, vec!["crates/c/src/lib.rs".to_string()]);

    let pushes = json!([gated_landing(&first, &merge, 100, 5000)]);
    let missions = json!([
        {"id": 4, "features_file": "docs/feature-map/registry.json", "sources": [&source]},
        // The same source again: one store read and one git log serve both.
        {"id": 7, "features_file": "docs/feature-map/registry.json", "sources": [&source]},
        // No mapping, or a source that is not a local path: never read.
        {"id": 5, "sources": [&source]},
        {"id": 6, "features_file": "registry.json", "sources": ["relative/source.git"]},
    ]);
    let reads = std::cell::Cell::new(0);
    let answer = owner_file_landings_of(missions.as_array().expect("missions"), |read| {
        reads.set(reads.get() + 1);
        (read == source).then(|| pushes.clone())
    });
    assert_eq!(reads.get(), 1, "one store read per source");
    assert_eq!(answer.keys().copied().collect::<Vec<_>>(), vec![4, 7]);
    let landings = &answer[&4];
    assert_eq!(answer[&7], *landings);
    // `from` is the older history; the window holds the commit and the
    // merge, which carries the side branch's file.
    assert_eq!(
        credited_in(landings, "crates/c/src/lib.rs"),
        Some((100, second))
    );
    assert_eq!(
        credited_in(landings, "web/src/d.ts"),
        Some((100, merge.clone()))
    );
    assert_eq!(credited_in(landings, "crates/a/src/lib.rs"), None);
    assert_eq!(credited_in(landings, "crates/b/src/lib.rs"), None);
    assert!(landings.values().all(|landing| landing.commit != side));
    assert_eq!(landings.len(), 2);
    assert_eq!(landings["web/src/d.ts"].request, Some(99));
    assert_eq!(landings["web/src/d.ts"].reason.as_deref(), Some("stack"));
    assert_eq!(
        cached_file_landings(&(source.clone(), 100)).as_ref(),
        Some(landings)
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// While the newest landing is unchanged the cache answers without git;
/// a newer landing whose read fails attributes nothing and is not
/// cached, so the next read runs git again and recovers, replacing the
/// older entry.
#[test]
fn owner_landings_cache_good_reads_only_and_follow_a_newer_landing() {
    let (root, work, source, [first, second, _side, merge]) =
        bare_repository_with_a_merge("owner-landings-cache");
    let pushes = json!([gated_landing(&first, &merge, 100, 5000)]);
    let windows = applied_gated_windows(&pushes);
    let landings = source_file_landings(&source, &windows);
    assert_eq!(landings.len(), 2);
    let older = (source.clone(), 100);
    assert_eq!(cached_file_landings(&older).as_ref(), Some(&landings));

    // With the repository moved away a git run would fail: the answer
    // comes from the cache.
    let moved = root.join("source.moved");
    std::fs::rename(&source, &moved).expect("move the repository away");
    assert!(first_parent_log(&source, &merge).is_err());
    assert_eq!(source_file_landings(&source, &windows), landings);
    std::fs::rename(&moved, &source).expect("move the repository back");

    // A newer landing whose commit the repository does not hold yet.
    let third = commit_in(&work, "third", &["crates/e/src/lib.rs"]);
    let newer = json!([
        gated_landing(&merge, &third, 200, 6000),
        gated_landing(&first, &merge, 100, 5000),
    ]);
    let missions = json!([
        {"id": 4, "features_file": "docs/feature-map/registry.json", "sources": [&source]},
    ]);
    let read = || {
        owner_file_landings_of(missions.as_array().expect("missions"), |_| {
            Some(newer.clone())
        })
    };
    let failed = read();
    assert!(
        failed.is_empty(),
        "a failed read credits nothing: {failed:?}"
    );
    assert_eq!(cached_file_landings(&(source.clone(), 200)), None);

    // Once the commit is there the next read runs git again.
    let work_path = work.to_string_lossy().to_string();
    crate::sources::test_git(&["-C", &work_path, "push", "-q", &source, "main"]).expect("push");
    let recovered = read();
    let landings = &recovered[&4];
    assert_eq!(
        credited_in(landings, "crates/e/src/lib.rs"),
        Some((200, third))
    );
    assert_eq!(
        credited_in(landings, "crates/c/src/lib.rs"),
        Some((100, second))
    );
    assert_eq!(credited_in(landings, "web/src/d.ts"), Some((100, merge)));
    assert_eq!(landings.len(), 3);
    assert_eq!(
        cached_file_landings(&(source.clone(), 200)).as_ref(),
        Some(landings)
    );
    assert_eq!(cached_file_landings(&older), None);
    let _ = std::fs::remove_dir_all(&root);
}
