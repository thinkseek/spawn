//! [`LocalWorkspaceStore`] contract tests for pure-D6 workspace storage and
//! root claim fail-closed rejection of retired backends.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use spawn_core::contract;
use spawn_core::id::BranchName;
use spawn_core::port::{
    Branch, Commit, MOUNT_CANCELLED, SetAside, UNMOUNT_IN_USE, WorkspaceError, WorkspaceStore,
};
use spawn_host::{
    BACKEND_MARKER, CasMerkleStore, D6RefKind, D6StoreOptions, InMemoryRefLedger,
    LocalWorkspaceStore, PublishRequest, SET_ASIDE_WAITS, Scratch, WorkspaceBackend, claim_root,
    root_backend,
};

fn build_seed_tree(cas: &CasMerkleStore) -> spawn_cas::Digest {
    let (b_readme, s_readme) = cas.put_bytes_blob(b"base readme\n").unwrap();
    let (b_lib, s_lib) = cas.put_bytes_blob(b"pub fn lib() {}\n").unwrap();
    let (b_old, s_old) = cas.put_bytes_blob(b"// kept by main\n").unwrap();
    let src_tree = cas
        .put_tree_cached(
            &spawn_cas::Tree::from_entries(vec![
                spawn_cas::TreeEntry::file(b"lib.rs".to_vec(), &b_lib, s_lib),
                spawn_cas::TreeEntry::file(b"old.rs".to_vec(), &b_old, s_old),
            ])
            .unwrap(),
        )
        .unwrap();
    let (b_link, s_link) = cas.put_bytes_blob(b"README").unwrap();
    cas.put_tree_cached(
        &spawn_cas::Tree::from_entries(vec![
            spawn_cas::TreeEntry::file(b"README".to_vec(), &b_readme, s_readme),
            spawn_cas::TreeEntry::symlink(b"link".to_vec(), &b_link, s_link),
            spawn_cas::TreeEntry::dir(b"src".to_vec(), &src_tree),
        ])
        .unwrap(),
    )
    .unwrap()
}

fn seed_d6_store(root: &Path, project: &str) -> LocalWorkspaceStore {
    let cas = Arc::new(CasMerkleStore::open(root.join(".d6/cas")).unwrap());
    let ledger = Arc::new(InMemoryRefLedger::new());
    let tree = build_seed_tree(&cas);
    let body = spawn_host::format_commit_body(
        "spawn-test <spawn@localhost> 1000 +0000",
        "spawn-test <spawn@localhost> 1000 +0000",
        "seed\n",
    );
    cas.publish_snapshot(
        ledger.as_ref(),
        &PublishRequest {
            project,
            ref_name: "main",
            kind: D6RefKind::Main,
            expected_ref: None,
            tree: &tree,
            parents: &[],
            commit_body: &body,
            created_at_ms: 1_000_000,
            reason: "seed main",
            landing_task_id: None,
        },
    )
    .unwrap();
    let opts = D6StoreOptions::new(cas, ledger, spawn_host::DEFAULT_MAX_FILE_BYTES);
    LocalWorkspaceStore::d6(project, root, opts)
}

fn branch(name: &str) -> BranchName {
    BranchName::new(name.to_string()).unwrap()
}

fn code<T: std::fmt::Debug>(result: Result<T, WorkspaceError>) -> String {
    match result {
        Err(WorkspaceError::Refused { code, .. }) => code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn files(directory: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, at: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in fs::read_dir(at).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let name = entry.file_name();
            if at == root && (name == ".git" || name == ".spawn" || name == ".d6") {
                continue;
            }
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let kind = entry.file_type().unwrap();
            if kind.is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.insert(relative, target.as_os_str().as_encoded_bytes().to_vec());
            } else if kind.is_dir() {
                walk(root, &path, out);
            } else {
                out.insert(relative, fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(directory, directory, &mut out);
    out
}

#[test]
fn constructors_name_d6_engine_and_reject_retired_backends() {
    let scratch = Scratch::new("local-store-names");
    let store = seed_d6_store(&scratch.join("d6"), "proj-names");
    assert_eq!(store.backend_name(), "d6");
    assert_eq!(store.backend(), WorkspaceBackend::D6);
    assert_eq!(WorkspaceBackend::default(), WorkspaceBackend::D6);
    assert_eq!(WorkspaceBackend::parse("d6"), Some(WorkspaceBackend::D6));
    assert!(store.claim().is_ok());
    for retired in [
        "auto",
        "git",
        "cow",
        "overlay",
        "d6-shadow",
        "d6_shadow",
        "zfs",
    ] {
        assert_eq!(WorkspaceBackend::parse(retired), None, "{retired}");
    }
}

#[test]
fn d6_engine_mounts_sets_aside_and_unmounts() {
    let scratch = Scratch::new("local-store-d6-lifecycle");
    let store = seed_d6_store(&scratch.join("d6-root"), "proj-lifecycle");
    let d6 = store.d6_workspace();
    let main_snap = d6.main_snapshot().unwrap().unwrap();
    let main_oid = main_snap.git_oid.to_hex();
    let main_tree = main_snap.tree.clone();
    let agent = "agent-d6";
    let b = branch(agent);
    assert!(matches!(
        store.ensure_branch(&b, None).unwrap(),
        Branch::Created(_)
    ));

    let cancelled = store.mount_when(&b, &|| Err("not wanted".to_string()));
    assert_eq!(code(cancelled), MOUNT_CANCELLED);

    let workspace = store.mount_when(&b, &|| Ok(())).unwrap();
    assert!(store.is_mounted(&workspace));
    assert!(store.hold(&workspace).is_some());
    let view = PathBuf::from(workspace.path());
    let fresh = files(&view);
    assert_eq!(fresh.get("README").unwrap(), b"base readme\n");

    fs::write(view.join("README"), "changed\n").unwrap();
    fs::write(view.join("new.txt"), "new\n").unwrap();
    fs::remove_file(view.join("src/old.rs")).unwrap();
    let first = store.commit(&workspace, "work").unwrap();
    assert!(matches!(first, Commit::Created(_)));
    fs::create_dir_all(view.join("deep/er")).unwrap();
    fs::write(view.join("deep/er/more.txt"), "more\n").unwrap();
    let worked = store.branch_head(&b).unwrap().unwrap().to_string();

    let waits = store.set_aside_when(&b, None, "spawn: set aside #1", &|| {
        Err("a turn runs".to_string())
    });
    assert_eq!(code(waits), SET_ASIDE_WAITS);
    assert_eq!(store.branch_head(&b).unwrap().unwrap().to_string(), worked);
    assert!(view.join("deep/er/more.txt").is_file());

    let made = store
        .set_aside_when(&b, None, "spawn: set aside #1", &|| Ok(()))
        .unwrap();
    let SetAside::Created {
        commit,
        kept,
        files: changed,
    } = made.clone()
    else {
        panic!("{made:?}");
    };
    let head = store.branch_head(&b).unwrap().unwrap().to_string();
    assert_eq!(head, commit.to_string());
    let head_snap = d6.resolve_snapshot(&head).unwrap();
    assert_eq!(head_snap.tree, main_tree);
    let kept_snap = d6.resolve_snapshot(kept.as_str()).unwrap();
    let worked_snap = d6.resolve_snapshot(&worked).unwrap();
    assert_eq!(kept_snap.parents, vec![worked_snap.id]);
    let kept_flat = d6.store().flatten_tree(&kept_snap.tree).unwrap();
    let more_digest = kept_flat
        .get(b"deep/er/more.txt".as_slice())
        .unwrap()
        .digest()
        .unwrap();
    assert_eq!(d6.store().cas().read_blob(&more_digest).unwrap(), b"more\n");

    let mut changed = changed;
    changed.sort();
    assert_eq!(
        changed,
        ["README", "deep/er/more.txt", "new.txt", "src/old.rs"]
    );
    assert_eq!(files(&view), fresh);
    assert!(!view.join("deep").exists());
    assert!(store.is_mounted(&workspace));

    let again = store
        .set_aside_when(&b, None, "spawn: set aside #1", &|| Ok(()))
        .unwrap();
    assert_eq!(again, made);
    assert_eq!(
        store
            .set_aside_when(&b, Some(&main_oid), "spawn: set aside #2", &|| Ok(()))
            .unwrap(),
        SetAside::Unchanged
    );
    assert_eq!(store.commit(&workspace, "idle").unwrap(), Commit::Unchanged);
    fs::write(view.join("after.txt"), "after\n").unwrap();
    let Commit::Created(after) = store.commit(&workspace, "after").unwrap() else {
        panic!("no commit after the set-aside");
    };
    let after_snap = d6.resolve_snapshot(after.as_str()).unwrap();
    let commit_snap = d6.resolve_snapshot(commit.as_str()).unwrap();
    assert_eq!(after_snap.parents, vec![commit_snap.id]);

    let refused = store.unmount_when(&workspace, &|| {
        Err(WorkspaceError::Refused {
            code: UNMOUNT_IN_USE.to_string(),
            message: "in use".to_string(),
        })
    });
    assert_eq!(code(refused), UNMOUNT_IN_USE);
    assert!(store.is_mounted(&workspace));
    store.unmount_when(&workspace, &|| Ok(())).unwrap();
    assert!(!store.is_mounted(&workspace));
    let _ = d6.ledger();
}

#[test]
fn d6_engine_sets_aside_an_unmounted_branch() {
    let scratch = Scratch::new("local-store-unmounted");
    let store = seed_d6_store(&scratch.join("d6-root"), "proj-unmounted");
    let main = store
        .d6_workspace()
        .main_snapshot()
        .unwrap()
        .unwrap()
        .git_oid
        .to_hex();
    let b = branch("idle-d6");
    store.ensure_branch(&b, None).unwrap();
    let workspace = store.mount(&b).unwrap();
    let view = PathBuf::from(workspace.path());
    fs::write(view.join("work.txt"), "work\n").unwrap();
    let Commit::Created(work) = store.commit(&workspace, "work").unwrap() else {
        panic!("no commit");
    };
    store.unmount(&workspace).unwrap();

    let made = store
        .set_aside(&b, Some(&main), "spawn: set aside #9")
        .unwrap();
    let SetAside::Created { kept, files, .. } = made else {
        panic!("{made:?}");
    };
    assert_eq!(kept, work);
    assert_eq!(files, ["work.txt"]);
    let workspace = store.mount(&b).unwrap();
    let view = PathBuf::from(workspace.path());
    assert!(!view.join("work.txt").exists());
    assert!(view.join("README").is_file());
    store.unmount(&workspace).unwrap();
}

#[test]
fn d6_engine_passes_the_shared_workspace_contract() {
    let scratch = Scratch::new("local-store-contract");
    let store = seed_d6_store(&scratch.join("d6"), "proj-contract");
    contract::workspace_store("local_d6", &store);
}

#[test]
fn a_root_is_claimed_for_d6_and_fails_closed_on_retired_roots() {
    let scratch = Scratch::new("local-store-claim");
    let root = scratch.join("root");
    assert_eq!(root_backend(&root).unwrap(), None);
    let d6_store = seed_d6_store(&root, "proj-claim");
    d6_store.claim().unwrap();
    assert_eq!(
        fs::read_to_string(root.join(BACKEND_MARKER)).unwrap(),
        "d6\n"
    );
    d6_store.claim().unwrap();
    assert_eq!(root_backend(&root).unwrap(), Some(WorkspaceBackend::D6));
    let leftovers: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| {
            name.to_string_lossy()
                .starts_with(&format!("{BACKEND_MARKER}."))
        })
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // Unmarked non-D6 workspace directory without `.d6/`: refused fail-closed, writes nothing.
    let legacy = scratch.join("legacy-unmarked");
    fs::create_dir_all(legacy.join("agent_1")).unwrap();
    fs::write(legacy.join("agent_1/.git"), "gitdir: /nowhere\n").unwrap();
    assert!(root_backend(&legacy).is_err());
    assert!(claim_root(&legacy, WorkspaceBackend::D6).is_err());
    assert!(!legacy.join(BACKEND_MARKER).exists());

    // Retired and unknown markers fail closed.
    for marker in ["git\n", "cow\n", "overlay\n", "d6-shadow\n", "zfs\n"] {
        fs::write(root.join(BACKEND_MARKER), marker).unwrap();
        assert!(root_backend(&root).is_err(), "{marker:?}");
        assert!(
            claim_root(&root, WorkspaceBackend::D6).is_err(),
            "{marker:?}"
        );
    }

    // Retired backend directories also fail closed.
    let retired_dir = scratch.join("retired-cow");
    fs::create_dir_all(retired_dir.join(".cow")).unwrap();
    assert!(root_backend(&retired_dir).is_err());
    assert!(claim_root(&retired_dir, WorkspaceBackend::D6).is_err());
}
