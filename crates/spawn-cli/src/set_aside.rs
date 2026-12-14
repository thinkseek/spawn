//! Set aside a cancelled resident task's work before its next delivery (docs/storage.md).

use std::path::Path;
use std::sync::Arc;

use spawn_core::event::{ArtifactRef, CheckpointReason, EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, BranchName, CommitId, SessionId};
use spawn_core::port::{EventLog, SetAside, WorkspaceError, WorkspaceStore};
use spawn_host::{SET_ASIDE_FILES, SET_ASIDE_WAITS};
use spawn_postgres::PostgresStore;

use crate::deliver::Cancelled;
use crate::sources;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Done {
    SetAside { commit: String, kept: String },
    Nothing,
    NoBranch,
}

pub(crate) fn note(task: i64, done: &Done) -> String {
    match done {
        Done::SetAside { commit, kept } => format!(
            "Its work was set aside, not lost: commit {kept} on your branch holds it, and \
             commit {commit} on top of it returned your workspace to the checkpoint task #{task} \
             started from. None of it is in your workspace now, except files a checkpoint \
             leaves out (over the size cap, or not regular files): those are on no branch and \
             stay where they are, and one that was in the way of a file of that checkpoint is \
             under `{SET_ASIDE_FILES}/{kept}/`. Do not redo the work."
        ),
        Done::Nothing => {
            format!("Task #{task} changed nothing a checkpoint holds, so nothing was set aside.")
        }
        Done::NoBranch => String::new(),
    }
}

pub(crate) fn waits(task: i64, why: &str) -> String {
    format!("task #{task}'s cancel notice waits while {why}; tried again next pass")
}

#[cfg(test)]
pub(crate) fn set_aside(
    store: &Arc<PostgresStore>,
    root: &Path,
    cancelled: &Cancelled,
) -> Result<Done, String> {
    set_aside_when(store, root, cancelled, &|| Ok(()))
}

pub(crate) fn set_aside_when(
    store: &Arc<PostgresStore>,
    root: &Path,
    cancelled: &Cancelled,
    ready: &dyn Fn() -> Result<(), String>,
) -> Result<Done, String> {
    let agent = cancelled.agent_id.as_str();
    let source = match store.agent_source(agent) {
        Ok(Some(source)) => source,
        Ok(None) => {
            ready().map_err(|why| waits(cancelled.id, &why))?;
            return Ok(Done::NoBranch);
        }
        Err(error) => return Err(format!("mission source of {agent}: {error}")),
    };
    let mirror = sources::mirror_path(root, source.as_deref()).map_err(|e| e.to_string())?;
    let workspaces = crate::config::WorkspaceSettings::from_env(root)?.one_shot(
        &mirror,
        root,
        Arc::clone(store),
    );
    let routed = workspaces.routed_store(agent).map_err(|e| e.to_string())?;
    let d6 = routed.d6_workspace();
    if let Some(commit) = &cancelled.set_aside {
        ready().map_err(|why| waits(cancelled.id, &why))?;
        let snap = match spawn_cas::Digest::parse(commit) {
            Ok(d) => d6.ledger().get_snapshot(&d).map_err(|e| e.to_string())?,
            Err(_) => d6.resolve_snapshot(commit).ok(),
        };
        let kept = if let Some(parent_id) = snap.and_then(|s| s.parents.into_iter().next()) {
            d6.ledger()
                .get_snapshot(&parent_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| {
                    format!("the work under set-aside {commit}: missing parent {parent_id}")
                })?
                .git_oid
                .to_hex()
        } else if mirror.exists() {
            let path = mirror.to_string_lossy();
            sources::git(&["--git-dir", &path, "rev-parse", &format!("{commit}^1")])
                .map_err(|e| format!("the work under set-aside {commit}: {e}"))?
        } else {
            return Err(format!(
                "the work under set-aside {commit}: parent snapshot missing"
            ));
        };
        publish_set_aside(&workspaces, agent);
        return Ok(Done::SetAside {
            commit: commit.clone(),
            kept,
        });
    }
    let branch = BranchName::new(agent).map_err(|e| e.to_string())?;
    let start = start_after_rewrite(store, d6, cancelled)?;
    let message = format!(
        "spawn: set aside the work of cancelled task #{} (this tree is the checkpoint it \
         started from; the work stays in the parent)",
        cancelled.id
    );
    match workspaces
        .set_aside_when(&branch, start.as_deref(), &message, ready)
        .map_err(|e| match e {
            WorkspaceError::Refused { code, message } if code == SET_ASIDE_WAITS => {
                waits(cancelled.id, &message)
            }
            e => format!("set aside the work of task #{}: {e}", cancelled.id),
        })? {
        SetAside::Unchanged => Ok(Done::Nothing),
        SetAside::Created {
            commit,
            kept,
            files,
        } => {
            record(
                store,
                workspaces.project(),
                cancelled,
                &branch,
                &commit,
                files,
            )?;
            publish_set_aside(&workspaces, agent);
            Ok(Done::SetAside {
                commit: commit.as_str().to_string(),
                kept: kept.as_str().to_string(),
            })
        }
    }
}

fn publish_set_aside(workspaces: &crate::sources::MissionWorkspaces, agent: &str) {
    if let Err(error) = workspaces.publish_agent(agent) {
        eprintln!("sources: publish the set-aside of {agent}: {error}");
    }
}

fn start_after_rewrite(
    store: &PostgresStore,
    d6: &spawn_host::d6_workspace::D6Workspace<spawn_host::workspace::DynRefLedger>,
    cancelled: &Cancelled,
) -> Result<Option<String>, String> {
    let Some(start) = cancelled.start.as_deref() else {
        return Ok(None);
    };
    let Some(reason) = crate::rewrite_guard::why_old_d6(store, d6, start)? else {
        return Ok(Some(start.to_string()));
    };
    crate::rewrite_guard::refused(store, "set-aside", cancelled.id, start, &reason)?;
    eprintln!(
        "set aside the work of task #{}: {reason}; setting aside to the branch's base with main",
        cancelled.id
    );
    Ok(None)
}

fn record(
    store: &PostgresStore,
    project: &str,
    cancelled: &Cancelled,
    branch: &BranchName,
    commit: &CommitId,
    files: Vec<String>,
) -> Result<(), String> {
    store
        .append(NewEvent {
            agent_id: AgentId::new(cancelled.agent_id.as_str()).map_err(|e| e.to_string())?,
            session_id: SessionId::new(cancelled.session_id.as_str()).map_err(|e| e.to_string())?,
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some(format!("set-aside:{}", cancelled.id)),
            kind: EventKind::ArtifactCommitted {
                reason: CheckpointReason::SetAside,
                artifact: ArtifactRef {
                    project: project.to_string(),
                    branch: branch.clone(),
                    commit: commit.clone(),
                },
                files,
            },
        })
        .map(drop)
        .map_err(|e| format!("record the set-aside of task #{}: {e}", cancelled.id))
}

#[cfg(test)]
mod tests {
    use super::{Done, note};

    #[test]
    fn the_note_says_where_the_work_is() {
        let text = note(
            7,
            &Done::SetAside {
                commit: "c0ffee".into(),
                kept: "beef".into(),
            },
        );
        for needle in ["beef", "c0ffee", "task #7", ".spawn/set-aside/beef/"] {
            assert!(text.contains(needle), "{text}");
        }
        assert!(note(7, &Done::Nothing).contains("nothing was set aside"));
        assert!(note(7, &Done::NoBranch).is_empty());
    }
}
