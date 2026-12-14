//! Prevents pre-rewrite history from being written back into refs (objective 177).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::json;
use spawn_postgres::PostgresStore;

use crate::sources;

const PROOFS_KEPT: usize = 64;

#[derive(Default)]
struct Proofs {
    olds: Option<Arc<HashSet<String>>>,
    clean: VecDeque<String>,
    old: VecDeque<(String, String)>,
}

fn proofs() -> &'static Mutex<HashMap<String, Proofs>> {
    static PROOFS: OnceLock<Mutex<HashMap<String, Proofs>>> = OnceLock::new();
    PROOFS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn with_proofs<T>(key: &str, act: impl FnOnce(&mut Proofs) -> T) -> T {
    let mut all = proofs()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    act(all.entry(key.to_string()).or_default())
}

enum ProofLookup {
    Proven(Option<String>),
    NeedWalk(Arc<HashSet<String>>, VecDeque<String>),
}

fn lookup_proof_or_load(store: &PostgresStore, key: &str, id: &str) -> Result<ProofLookup, String> {
    let (olds, clean, proven) = with_proofs(key, |p| {
        let proven = if p.clean.iter().any(|c| c == id) {
            Some(None)
        } else {
            p.old
                .iter()
                .find(|(old, _)| old == id)
                .map(|(_, reason)| Some(reason.clone()))
        };
        (p.olds.clone(), p.clean.clone(), proven)
    });
    if let Some(p) = proven {
        return Ok(ProofLookup::Proven(p));
    }
    let olds = if let Some(olds) = olds {
        olds
    } else {
        let loaded = Arc::new(store.commit_map_olds().map_err(|e| e.to_string())?);
        with_proofs(key, |p| p.olds = Some(loaded.clone()));
        loaded
    };
    Ok(ProofLookup::NeedWalk(olds, clean))
}

fn record_proof(key: &str, id: String, extra_clean: Option<String>, reason: Option<&String>) {
    with_proofs(key, |p| match reason {
        None => {
            p.clean.push_back(id);
            if let Some(extra) = extra_clean {
                p.clean.push_back(extra);
            }
            while p.clean.len() > PROOFS_KEPT {
                p.clean.pop_front();
            }
        }
        Some(r) => {
            p.old.push_back((id, r.clone()));
            while p.old.len() > PROOFS_KEPT {
                p.old.pop_front();
            }
        }
    });
}

fn old_history_reason(commit: &str, count: usize, first: &str) -> String {
    format!(
        "the commit {commit} is built on the history before the rewrite: {count} commit(s) of its \
         history were changed or dropped by it (the first: {first})"
    )
}

fn direct_commit_map_reason(store: &PostgresStore, commit: &str) -> Result<Option<String>, String> {
    match store.commit_map_entry(commit).map_err(|e| e.to_string())? {
        Some(None) => Ok(Some(format!(
            "the commit {commit} was dropped by the history rewrite"
        ))),
        Some(Some(new)) if !new.eq_ignore_ascii_case(commit) => Ok(Some(format!(
            "the commit {commit} is from before the history rewrite (now {new})"
        ))),
        _ => Ok(None),
    }
}

pub(crate) fn why_old(
    store: &PostgresStore,
    git_dir: &str,
    commit: &str,
) -> Result<Option<String>, String> {
    why_old_walked(store, git_dir, commit).map(|(reason, _)| reason)
}

pub(crate) fn why_old_d6(
    store: &PostgresStore,
    d6: &spawn_host::d6_workspace::D6Workspace<spawn_host::workspace::DynRefLedger>,
    commit: &str,
) -> Result<Option<String>, String> {
    if store.commit_map_size().map_err(|e| e.to_string())? == 0 {
        return Ok(None);
    }
    if let Some(reason) = direct_commit_map_reason(store, commit)? {
        return Ok(Some(reason));
    }
    let root_snap = if let Ok(digest) = spawn_cas::Digest::parse(commit) {
        d6.ledger().get_snapshot(&digest)
    } else if let Ok(oid) = spawn_cas::GitOid::parse_hex(commit) {
        d6.ledger().get_snapshot_by_oid(&oid)
    } else {
        Ok(None)
    }
    .map_err(|err| format!("read D6 snapshot {commit}: {err}"))?;
    let Some(root_snap) = root_snap else {
        return Ok(Some(format!(
            "the commit {commit} is an unknown commit (in neither the commit map nor the D6 ledger)"
        )));
    };
    let key = format!("d6:{}", d6.project_name());
    let id = commit.to_ascii_lowercase();
    let (olds, clean) = match lookup_proof_or_load(store, &key, &id)? {
        ProofLookup::Proven(p) => return Ok(p),
        ProofLookup::NeedWalk(olds, clean) => (olds, clean),
    };
    let clean_set: HashSet<String> = clean.into_iter().collect();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::from([root_snap.id.clone()]);
    let mut old_hits = Vec::new();
    while let Some(snap_id) = queue.pop_front() {
        if !visited.insert(snap_id.clone()) {
            continue;
        }
        let Some(snap) = d6
            .ledger()
            .get_snapshot(&snap_id)
            .map_err(|err| format!("walk D6 snapshot {snap_id}: {err}"))?
        else {
            return Err(format!("missing ancestor snapshot {snap_id} for {commit}"));
        };
        let oid_lower = snap.git_oid.to_hex().to_ascii_lowercase();
        if clean_set.contains(&oid_lower) || clean_set.contains(&snap.id.to_string()) {
            continue;
        }
        if olds.contains(&oid_lower) {
            old_hits.push(snap.git_oid.to_hex());
        }
        for parent in snap.parents {
            if !visited.contains(&parent) {
                queue.push_back(parent);
            }
        }
    }
    let reason = old_hits
        .first()
        .map(|first| old_history_reason(commit, old_hits.len(), first));
    let oid_hex = root_snap.git_oid.to_hex();
    let extra = (!oid_hex.eq_ignore_ascii_case(commit)).then(|| oid_hex.to_ascii_lowercase());
    record_proof(&key, id, extra, reason.as_ref());
    Ok(reason)
}

fn why_old_walked(
    store: &PostgresStore,
    git_dir: &str,
    commit: &str,
) -> Result<(Option<String>, usize), String> {
    if store.commit_map_size().map_err(|e| e.to_string())? == 0 {
        return Ok((None, 0));
    }
    if let Some(reason) = direct_commit_map_reason(store, commit)? {
        return Ok((Some(reason), 0));
    }
    if sources::git(&[
        "--git-dir",
        git_dir,
        "cat-file",
        "-e",
        &format!("{commit}^{{commit}}"),
    ])
    .is_err()
    {
        return Ok((
            Some(format!(
                "the commit {commit} is an unknown commit (in neither the commit map nor the repository)"
            )),
            0,
        ));
    }
    walk_history(store, git_dir, commit)
}

fn walk_history(
    store: &PostgresStore,
    git_dir: &str,
    commit: &str,
) -> Result<(Option<String>, usize), String> {
    let id = commit.to_ascii_lowercase();
    let (olds, clean) = match lookup_proof_or_load(store, git_dir, &id)? {
        ProofLookup::Proven(p) => return Ok((p, 0)),
        ProofLookup::NeedWalk(olds, clean) => (olds, clean),
    };
    let walk = |c: &VecDeque<String>| {
        let mut args = vec!["--git-dir", git_dir, "rev-list", commit];
        if !c.is_empty() {
            args.push("--not");
            args.extend(c.iter().map(String::as_str));
        }
        sources::git(&args)
    };
    let history = match walk(&clean) {
        Ok(h) => h,
        Err(_) if !clean.is_empty() => {
            with_proofs(git_dir, |p| p.clean.clear());
            walk(&VecDeque::new()).map_err(|e| format!("the history of {commit}: {e}"))?
        }
        Err(e) => return Err(format!("the history of {commit}: {e}")),
    };
    let walked: Vec<&str> = history
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let old: Vec<&str> = walked
        .iter()
        .copied()
        .filter(|l| olds.contains(&l.to_ascii_lowercase()))
        .collect();
    let reason = old
        .first()
        .map(|first| old_history_reason(commit, old.len(), first));
    record_proof(git_dir, id, None, reason.as_ref());
    Ok((reason, walked.len()))
}

pub(crate) fn refused(
    store: &PostgresStore,
    writer: &str,
    task: i64,
    commit: &str,
    reason: &str,
) -> Result<(), String> {
    let key = format!("rewrite_refused:{writer}:{task}:{commit}");
    match store.alert_record(&json!({
        "type": "alert.fired", "key": key, "kind": "rewrite_refused",
        "subject": format!("task #{task}"),
        "evidence": {"writer": writer, "task": task, "commit": commit, "reason": reason},
        "text": format!("task #{task}: {writer} refused: {reason}; it went on from main"),
        "notice": false,
    })) {
        Ok(_) => Ok(()),
        Err(e) if e.to_string().contains("was already fired") => Ok(()),
        Err(e) => Err(format!("record the refusal {key}: {e}")),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::{why_old, why_old_walked};
    use crate::sources::test_git as git;

    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn init_bare(repo: &str) -> String {
        git(&["init", "-q", "--bare", repo]).unwrap();
        git(&[
            "--git-dir",
            repo,
            "hash-object",
            "-t",
            "tree",
            "-w",
            "/dev/null",
        ])
        .unwrap()
    }

    fn commit_tree(repo: &str, tree: &str, parent: Option<&str>, message: &str) -> String {
        let mut args = vec![
            "--git-dir",
            repo,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit-tree",
            tree,
            "-m",
            message,
        ];
        if let Some(p) = parent {
            args.extend(["-p", p]);
        }
        git(&args).unwrap()
    }

    #[test]
    fn commit_and_incremental_history_walk_refusal_contract() {
        let s1 = spawn_postgres::testing::TestSchema::new("rewrite_guard");
        let store = s1.store();
        let base = Scratch(
            std::env::temp_dir().join(format!("spawn-rewrite-guard-{}", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(&base.0);
        let repo = base.0.join("repo.git").to_string_lossy().to_string();
        let empty = init_bare(&repo);
        let m0 = commit_tree(&repo, &empty, None, "m0");
        let m1 = commit_tree(&repo, &empty, Some(&m0), "m1");
        let e = commit_tree(&repo, &empty, Some(&m1), "e");
        let m1n = commit_tree(&repo, &empty, Some(&m0), "m1n");
        let on_old = commit_tree(&repo, &empty, Some(&e), "on_old");
        let new = commit_tree(&repo, &empty, Some(&m1n), "new");
        git(&["--git-dir", &repo, "update-ref", "refs/heads/main", &m1n]).unwrap();
        assert_eq!(why_old(&store, &repo, &m1), Ok(None));

        store
            .commit_map_load(&[
                (m0.clone(), Some(m0.clone())),
                (m1.clone(), Some(m1n.clone())),
                (e.clone(), None),
            ])
            .unwrap();
        assert_eq!(
            why_old(&store, &repo, &m1),
            Ok(Some(format!(
                "the commit {m1} is from before the history rewrite (now {m1n})"
            )))
        );
        assert_eq!(
            why_old(&store, &repo, &e),
            Ok(Some(format!(
                "the commit {e} was dropped by the history rewrite"
            )))
        );
        assert_eq!(
            why_old(&store, &repo, &on_old),
            Ok(Some(format!(
                "the commit {on_old} is built on the history before the rewrite: 2 commit(s) of its history were changed or dropped by it (the first: {e})"
            )))
        );
        let absent = "1".repeat(40);
        assert_eq!(
            why_old(&store, &repo, &absent),
            Ok(Some(format!(
                "the commit {absent} is an unknown commit (in neither the commit map nor the repository)"
            )))
        );
        assert_eq!(
            (why_old(&store, &repo, &new), why_old(&store, &repo, &m0)),
            (Ok(None), Ok(None))
        );

        // Incremental proof caching across mirror refs & own repo.
    }

    #[test]
    fn incremental_history_walk_and_proof_caching_contract() {
        let base = Scratch(
            std::env::temp_dir().join(format!("spawn-rewrite-guard-walk-{}", std::process::id())),
        );
        let _ = std::fs::remove_dir_all(&base.0);
        let s2 = spawn_postgres::testing::TestSchema::new("rewrite_guard_walk");
        let store2 = s2.store();
        let (mirror, own) = (
            base.0.join("mirror.git").to_string_lossy().to_string(),
            base.0.join("own.git").to_string_lossy().to_string(),
        );
        let em = init_bare(&mirror);
        let (mm0, mm1) = (
            commit_tree(&mirror, &em, None, "m0"),
            commit_tree(&mirror, &em, None, "m1"),
        );
        let wk = commit_tree(&mirror, &em, Some(&mm1), "w");
        let m1_new = commit_tree(&mirror, &em, Some(&mm0), "m1n");
        let wn = commit_tree(&mirror, &em, Some(&m1_new), "wn");
        let cp = commit_tree(&mirror, &em, Some(&wk), "cp");
        let nw = commit_tree(&mirror, &em, Some(&wn), "new");
        for (rf, at) in [
            ("refs/heads/main", &m1_new),
            ("refs/heads/old-main", &mm1),
            ("refs/spawn-integrate/resident", &wk),
            ("refs/heads/resident", &cp),
        ] {
            git(&["--git-dir", &mirror, "update-ref", rf, at]).unwrap();
        }
        let eo = init_bare(&own);
        let r0 = commit_tree(&own, &eo, None, "r0");
        let r1 = commit_tree(&own, &eo, Some(&r0), "r1");
        let r2 = commit_tree(&own, &eo, Some(&r1), "r2");
        let r3 = commit_tree(&own, &eo, Some(&r2), "r3");
        let r4 = commit_tree(&own, &eo, Some(&r3), "r4");
        let o1 = commit_tree(&own, &eo, Some(&r0), "o1");
        let o2 = commit_tree(&own, &eo, Some(&o1), "o2");
        let hx = commit_tree(&own, &eo, Some(&o2), "x");
        store2
            .commit_map_load(&[
                (mm0.clone(), Some(mm0)),
                (mm1, Some(m1_new)),
                (wk.clone(), Some(wn)),
                (o1.clone(), None),
            ])
            .unwrap();
        assert_eq!(
            why_old(&store2, &mirror, &cp),
            Ok(Some(format!(
                "the commit {cp} is built on the history before the rewrite: 2 commit(s) of its history were changed or dropped by it (the first: {wk})"
            )))
        );
        assert_eq!(why_old(&store2, &mirror, &nw), Ok(None));
        let walked = |cid: &str| why_old_walked(&store2, &own, cid).unwrap();
        assert_eq!(
            (walked(&r3), walked(&r4), walked(&r4), walked(&r2)),
            ((None, 4), (None, 1), (None, 0), (None, 0))
        );
        let xr = format!(
            "the commit {hx} is built on the history before the rewrite: 1 commit(s) of its history were changed or dropped by it (the first: {o1})"
        );
        assert_eq!(
            (walked(&hx), walked(&hx)),
            ((Some(xr.clone()), 3), (Some(xr), 0))
        );
    }
}
