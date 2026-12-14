//! Resolve recorded commit ids through the post-rewrite commit map (objective 178).

use std::path::Path;
use std::process::Stdio;

use spawn_core::port::StoreError;
use spawn_postgres::PostgresStore;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CommitNow {
    Commit(String),
    Dropped,
    Unknown,
}

impl CommitNow {
    pub(crate) fn of(
        commit: &str,
        entry: Option<&Option<String>>,
        held: impl FnOnce() -> bool,
    ) -> Self {
        match entry {
            Some(Some(new)) => Self::Commit(new.clone()),
            Some(None) => Self::Dropped,
            None if held() => Self::Commit(commit.to_string()),
            None => Self::Unknown,
        }
    }

    pub(crate) fn id_or_why(self, what: &str, commit: &str) -> Result<String, String> {
        match self {
            Self::Commit(id) => Ok(id),
            Self::Dropped => Err(format!(
                "{what} {commit} was dropped by the history rewrite (the commit map names no new \
                 commit for it)"
            )),
            Self::Unknown => Err(format!(
                "{what} {commit} is an unknown commit (in neither the commit map nor the source)"
            )),
        }
    }
}

pub(crate) fn commit_now(
    store: &PostgresStore,
    repository: &Path,
    commit: &str,
) -> Result<CommitNow, StoreError> {
    let entry = store.commit_map_entry(commit)?;
    Ok(CommitNow::of(commit, entry.as_ref(), || {
        held(repository, commit)
    }))
}

pub(crate) fn held(repository: &Path, commit: &str) -> bool {
    if commit.is_empty() || commit.starts_with('-') {
        return false;
    }
    crate::sources::controller_git()
        .arg("-C")
        .arg(repository)
        .args(["cat-file", "-e", &format!("{commit}^{{commit}}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::{CommitNow, held};
    use std::cell::Cell;
    use std::path::Path;

    #[test]
    fn commit_now_resolution_messages_and_option_guard_contract() {
        let asked = Cell::new(false);
        assert_eq!(
            CommitNow::of("old", Some(&Some("new".into())), || {
                asked.set(true);
                true
            }),
            CommitNow::Commit("new".into())
        );
        assert!(!asked.get());
        assert_eq!(
            CommitNow::of("old", Some(&None), || true),
            CommitNow::Dropped
        );
        assert_eq!(
            CommitNow::of("abc", None, || true),
            CommitNow::Commit("abc".into())
        );
        assert_eq!(CommitNow::of("abc", None, || false), CommitNow::Unknown);

        assert_eq!(
            CommitNow::Commit("n".into()).id_or_why("--from", "o"),
            Ok("n".into())
        );
        assert_eq!(
            CommitNow::Dropped.id_or_why("--from", "e1"),
            Err("--from e1 was dropped by the history rewrite (the commit map names no new commit for it)".into())
        );
        assert_eq!(
            CommitNow::Unknown.id_or_why("the controller's commit", "u1"),
            Err("the controller's commit u1 is an unknown commit (in neither the commit map nor the source)".into())
        );
        assert!(!held(Path::new("."), "--all") && !held(Path::new("."), ""));
    }
}
