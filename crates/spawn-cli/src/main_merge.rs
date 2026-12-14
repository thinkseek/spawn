//! The source's main merged into an agent's mounted, idle workspace, with
//! conflict markers when the two conflict (docs/storage.md, "Main into a
//! workspace").
//!
//! The Bridge merges main into a branch only when an execution starts or
//! resumes, and only when it merges cleanly ([`spawn_core::bridge`]). A
//! long-lived worker never restarts, so its branch would never get main, and
//! every piece of its work after main moved would be judged `conflict` with
//! nothing in the workspace to resolve. Two moments merge main into it
//! instead, both while the agent is idle at its prompt:
//!
//! - the integrator's `conflict` verdict ([`crate::integrate`]), before the
//!   verdict is recorded, so the note sent back names the files that now
//!   carry markers;
//! - the delivery of a task typed into a live worker
//!   ([`crate::dispatch::step`]), so the task starts from main and its
//!   brief says what the merge did.
//!
//! Both go through [`WorkspaceStore::merge_base_when`] of the mission's
//! store ([`sources::MissionWorkspaces`], which refreshes main from the
//! source): it takes the branch's lock, so it cannot race a checkpoint, and
//! it writes markers only where a content conflict shows them, leaving
//! `main` pending under `.merge/<agent>` as the second parent of the
//! checkpoint that resolves them. A clean merge is a `base_merged`
//! checkpoint, recorded, then pushed to the source before [`merge_main`]
//! returns (a push that fails stays queued on the process's pusher for the
//! source, which retries it); a conflict is recorded as `merge.conflicted`.
//!
//! **Only while the agent is idle.** Both moments are chosen while the
//! worker waits, but on facts read earlier: a human's input may have
//! started a turn since. So the store asks again, under the branch's lock,
//! after the fetch of main and right before it writes anything, on facts
//! read then ([`may_merge`], the rule a revision is typed in by). The Bridge
//! types under the same lock ([`WorkspaceStore::hold`]), so a turn typed in
//! meanwhile is seen. A worker that is not idle keeps its workspace as it
//! is: the merge is [`Merge::Busy`] and waits. The integrator's verdict then
//! says main is merged when the revision is typed in, and the dispatcher
//! merges it then; a delivery whose merge is busy is not sent this pass, and
//! is tried again on the next.
//!
//! **A re-assigned objective's work.** An ephemeral objective task whose
//! objective's earlier task ended without landing and left work starts from
//! that work, not from main ([`fork_from_prior`], called by the dispatcher
//! before the task's Start): its branch is created at the predecessor's last
//! checkpoint that is not a set-aside, and main is merged into it, cleanly
//! (a `base_merged` checkpoint, as at any start) or with its conflicts
//! marked as above, in the workspace mounted for the merge and committed
//! (a `base_merged` checkpoint naming no file) so the branch carries the
//! markers and the Start's mount keeps the pending merge. The Start's prompt
//! says which work it starts from and what the merge did ([`fork_note`]).
//!
//! A conflict markers cannot show (a file deleted on one side and changed on
//! the other, a rename, a binary file) changes nothing in the workspace but
//! a copy of main's version of each such file under [`MAIN_COPIES`], so the
//! worker, which cannot run git, has what it needs to resolve it. `.spawn/`
//! is never committed, and a mount exports the workspace afresh: the store
//! records the copies beside the workspace and every mount puts them back
//! while the conflict is open, so the note that names them still holds
//! after a resume.

use std::path::Path;
use std::sync::Arc;

use spawn_core::event::{ArtifactRef, CheckpointReason, EventKind, NewEvent, Source};
use spawn_core::id::{AgentId, BranchName, CommitId, SessionId, WorkspaceId};
use spawn_core::port::{BaseMerge, Commit, EventLog, MERGE_WAITS, WorkspaceError, WorkspaceStore};
use spawn_postgres::PostgresStore;

use crate::dispatch::Facts;
use crate::sources;

/// Where main's version of a file that conflicts without markers is copied,
/// relative to the workspace (`.spawn/` is never committed; every mount puts
/// the copies back while the conflict is open).
pub(crate) use spawn_host::MAIN_COPIES;

/// What merging main into an agent's workspace did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Merge {
    /// The branch already contains main (or a pending merge's markers are
    /// all resolved: the next checkpoint records it).
    Current,
    /// Main merged cleanly: the branch is at the merge `commit`; `files`
    /// changed in the workspace.
    Merged { commit: String, files: Vec<String> },
    /// Main conflicts with the branch, and `files` carry conflict markers in
    /// the workspace (written now, or by an earlier merge not resolved yet).
    Marked { files: Vec<String> },
    /// Main conflicts with the branch in `files` in a way markers cannot
    /// show; nothing in the workspace changed. `copied`: those of them main
    /// has, copied to [`MAIN_COPIES`]; the others main does not have.
    Unmarked {
        files: Vec<String>,
        copied: Vec<String>,
    },
    /// The agent has no workspace mounted under this root (or no mission
    /// with a source): nothing was merged.
    NotMounted,
    /// The agent was not idle (why): nothing was merged, and the merge
    /// waits for a moment it is ([`may_merge`]).
    Busy(String),
    /// The merge did not happen; why.
    Failed(String),
}

/// The workspace of `agent` mounted under `root`, if there is one
/// ([`mounted_for_settings`]).
#[cfg(test)]
fn mounted(root: &Path, agent: &str) -> Result<Option<WorkspaceId>, String> {
    mounted_for_settings(None, root, agent)
}

/// The workspace of `agent` mounted under `root` (or configured D6 L1
/// `tmpfs_root`): `None` when there is none. Something there that is not
/// a directory of its own (a link to one elsewhere, a file), or cannot be
/// read, is an error, never "not mounted": nothing is merged into, or
/// reconciled through, a path that may lead out of the workspace.
fn mounted_for_settings(
    settings: Option<&crate::config::WorkspaceSettings>,
    root: &Path,
    agent: &str,
) -> Result<Option<WorkspaceId>, String> {
    let l1 = settings
        .and_then(|settings| settings.d6.l1_policy())
        .map(|policy| spawn_host::canonical_root(&policy.tmpfs_root).join(agent));
    for directory in std::iter::once(root.join(agent)).chain(l1) {
        match std::fs::symlink_metadata(&directory) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                return WorkspaceId::new(format!("{agent}:{}", directory.display()))
                    .map(Some)
                    .map_err(|error| {
                        format!("{agent}'s workspace {}: {error}", directory.display())
                    });
            }
            Ok(_) => {
                return Err(format!(
                    "{agent}'s workspace {} is not a directory of its own (a link, or a file): \
                     not used",
                    directory.display()
                ));
            }
            Err(error) => {
                return Err(format!(
                    "{agent}'s workspace {}: {error}",
                    directory.display()
                ));
            }
        }
    }
    Ok(None)
}

/// Merge main into the workspace of `agent` mounted under `root`, through
/// `workspaces` (whose `main` is the one in `mirror`). The git half of
/// [`merge_main`], without the database.
#[cfg(test)]
pub(crate) fn into_workspace(
    workspaces: &dyn WorkspaceStore,
    mirror: &Path,
    root: &Path,
    agent: &str,
) -> Merge {
    into_workspace_when(workspaces, mirror, root, agent, &|| Ok(()))
}

/// [`into_workspace`], only while `ready` says the agent is idle, asked by
/// the store right before it would write ([`WorkspaceStore::merge_base_when`]).
#[cfg(test)]
pub(crate) fn into_workspace_when(
    workspaces: &dyn WorkspaceStore,
    _mirror: &Path,
    root: &Path,
    agent: &str,
    ready: &dyn Fn() -> Result<(), String>,
) -> Merge {
    match mounted(root, agent) {
        Ok(workspace) => into_workspace_when_with(
            workspace,
            workspaces,
            &|a| sources::read_main_copies_at(root, a),
            agent,
            ready,
        ),
        Err(error) => Merge::Failed(error),
    }
}

type MainCopiesReader<'r> = &'r dyn Fn(&str) -> Option<(String, Vec<String>)>;

fn into_workspace_when_with(
    workspace: Option<WorkspaceId>,
    workspaces: &dyn WorkspaceStore,
    read_copies: MainCopiesReader<'_>,
    agent: &str,
    ready: &dyn Fn() -> Result<(), String>,
) -> Merge {
    let Some(workspace) = workspace else {
        return Merge::NotMounted;
    };
    match workspaces.merge_base_when(&workspace, ready) {
        Ok(BaseMerge::Current) => Merge::Current,
        Ok(BaseMerge::Merged { commit, files }) => Merge::Merged {
            commit: commit.as_str().to_string(),
            files,
        },
        Ok(BaseMerge::Conflicted {
            files,
            marked: true,
        }) => Merge::Marked { files },
        Ok(BaseMerge::Conflicted {
            files,
            marked: false,
        }) => {
            // The store copied main's versions and recorded which; without
            // the record no file is known to be one main does not have.
            match read_copies(agent) {
                Some((_, copied)) => Merge::Unmarked { files, copied },
                None => Merge::Failed(format!(
                    "the record of main's copies for {agent} cannot be read"
                )),
            }
        }
        Err(WorkspaceError::Refused { code, message }) if code == MERGE_WAITS => {
            Merge::Busy(message)
        }
        Err(error) => Merge::Failed(error.to_string()),
    }
}

/// Whether main may be merged into the workspace of the session `facts`
/// describe now, or why not: no command in flight in the session (none
/// being typed, no start, resume or stop under way), and a worker that runs
/// sits idle at its prompt, its turn stopped, judged on its latest fact
/// ([`Facts::turn_stopped_idle`], what a revision waits for before it is
/// typed in). A session with no execution running has no turn to disturb.
/// A session the facts do not list is not known to be idle.
pub(crate) fn may_merge(facts: Option<&Facts>) -> Result<(), String> {
    let Some(facts) = facts else {
        return Err("its session has no facts yet".to_string());
    };
    if facts.has_open_command() {
        return Err("a command is in flight in its session".to_string());
    }
    if facts.stopping() {
        return Err("its worker's stop is under way".to_string());
    }
    if facts.live && !facts.turn_stopped_idle() {
        return Err("its worker is not idle at its prompt (a turn may be running)".to_string());
    }
    Ok(())
}

/// [`may_merge`] for `session`, on the dispatcher's facts read now, not the
/// ones a pass started with. Also what a cancel notice typed into a live
/// resident waits for before its task's work is set aside
/// ([`crate::set_aside::set_aside_when`]).
pub(crate) fn ready_to_merge(store: &PostgresStore, session: &str) -> Result<(), String> {
    let rows: Vec<Facts> = serde_json::from_value(
        store
            .dispatch_facts()
            .map_err(|error| format!("its session's facts could not be read: {error}"))?,
    )
    .map_err(|error| format!("its session's facts could not be read: {error}"))?;
    may_merge(rows.iter().find(|facts| facts.session_id == session))
}

/// Merge main into the mounted workspace of the mission agent `agent`
/// (session `session`) under `root`, through its mission's store, only while
/// the agent is idle ([`may_merge`], asked under the branch's lock), and
/// record what happened in the agent's session: a clean merge as a
/// `base_merged` `artifact.committed`, a conflict as `merge.conflicted`. A
/// merge commit is pushed before this returns; a push that failed is not
/// dropped but queued on the process's pusher for the source, which retries
/// it, and the integrator pushes a branch whose recorded checkpoint the
/// source lacks again ([`sources::push_recorded`]).
pub(crate) fn merge_main(
    store: &Arc<PostgresStore>,
    root: &Path,
    agent: &str,
    session: &str,
) -> Merge {
    let settings = match crate::config::WorkspaceSettings::from_env(root) {
        Ok(settings) => settings,
        Err(error) => return Merge::Failed(error),
    };
    merge_main_with_settings(store, &settings, root, agent, session)
}

pub(crate) fn merge_main_with_settings(
    store: &Arc<PostgresStore>,
    settings: &crate::config::WorkspaceSettings,
    root: &Path,
    agent: &str,
    session: &str,
) -> Merge {
    let source = match store.agent_source(agent) {
        Ok(Some(Some(source))) => source,
        Ok(_) => return Merge::NotMounted,
        Err(error) => return Merge::Failed(format!("mission source of {agent}: {error}")),
    };
    let workspace = match mounted_for_settings(Some(settings), root, agent) {
        Ok(Some(workspace)) => workspace,
        Ok(None) => return Merge::NotMounted,
        Err(error) => return Merge::Failed(error),
    };
    let mirror = match sources::mirror_path(root, Some(&source)) {
        Ok(mirror) => mirror,
        Err(error) => return Merge::Failed(error.to_string()),
    };
    let workspaces = settings.one_shot(&mirror, root, Arc::clone(store));
    let project = workspaces.project().to_string();
    // A merge whose record failed (here, or the Bridge's at a start) is
    // recorded from the branch now; one already recorded is a no-op.
    let earlier = workspaces
        .d6_head_clean_merge(agent)
        .map(|(commit, files)| Merge::Merged { commit, files });
    if let Some(earlier) = &earlier
        && let Err(error) = record(store, &project, agent, session, "-", earlier)
    {
        eprintln!("merge main into {agent}: record the earlier merge: {error}");
    }
    let ready = || ready_to_merge(store, session);
    let merge = into_workspace_when_with(
        Some(workspace),
        &workspaces,
        &|a| workspaces.main_copies(a),
        agent,
        &ready,
    );
    let head = BranchName::new(agent)
        .ok()
        .and_then(|branch| workspaces.branch_head(&branch).ok().flatten())
        .map_or_else(|| "-".to_string(), |commit| commit.as_str().to_string());
    // Recorded before the push: the published head has its record.
    if let Err(error) = record(store, &project, agent, session, &head, &merge) {
        eprintln!("merge main into {agent}: record (retried at its next merge): {error}");
    }
    // A one-shot store queues no push of its own: the merge reaches the
    // source's `spawn/<agent>` here, now that its record is in the log.
    if matches!(merge, Merge::Merged { .. } | Merge::Marked { .. })
        && let Err(error) = workspaces.publish_agent(agent)
    {
        eprintln!("merge main into {agent}: publish: {error}");
    }
    merge
}

/// Bring the branch of the mission agent `agent` (session `session`) under
/// `root` up to the work collected from a node onto the source's
/// `spawn/<agent>` (AR-5C), its mounted workspace with it, before local
/// work is admitted onto the branch
/// ([`sources::MissionWorkspaces::reconcile_published`]): asked only while
/// the agent is idle ([`ready_to_merge`]). Whether the branch moved; an
/// error (the delivery waits for a later pass) when it could not be done
/// now: a busy worker, a workspace with changes no checkpoint took, a
/// branch diverged from the collected work, a source that cannot be read.
/// `returned` names the commit of the agent's newest work returned from a
/// node recorded here (`PostgresStore::agent_remote_return_head`): the
/// branch must hold it afterwards, and an agent with no source to take it
/// from is an error too, never "nothing to do".
pub(crate) fn reconcile_remote_work(
    store: &Arc<PostgresStore>,
    root: &Path,
    agent: &str,
    session: &str,
    returned: Option<&str>,
) -> Result<bool, String> {
    if remote_work_source(store, agent, returned)?.is_none() {
        return Ok(false);
    }
    let settings = crate::config::WorkspaceSettings::from_env(root)?;
    reconcile_remote_work_with_settings(store, &settings, root, agent, session, returned)
}

/// The source `agent`'s branch takes its work returned from a node from
/// ([`reconcile_remote_work`]): `None` when it has none and no return is
/// recorded (nothing to do); an error when a return is recorded
/// (`returned`) but there is no source to take it from.
fn remote_work_source(
    store: &PostgresStore,
    agent: &str,
    returned: Option<&str>,
) -> Result<Option<String>, String> {
    match store.agent_source(agent) {
        Ok(Some(Some(source))) => Ok(Some(source)),
        Ok(_) => match returned {
            Some(commit) => Err(format!(
                "{agent} has work returned from a node ({commit}) but no mission source to take \
                 it from"
            )),
            None => Ok(None),
        },
        Err(error) => Err(format!("mission source of {agent}: {error}")),
    }
}

/// [`reconcile_remote_work`] under `settings`. A workspace path that is
/// not a directory of its own fails it before anything moves
/// ([`mounted_for_settings`]).
pub(crate) fn reconcile_remote_work_with_settings(
    store: &Arc<PostgresStore>,
    settings: &crate::config::WorkspaceSettings,
    root: &Path,
    agent: &str,
    session: &str,
    returned: Option<&str>,
) -> Result<bool, String> {
    let Some(source) = remote_work_source(store, agent, returned)? else {
        return Ok(false);
    };
    let workspace = mounted_for_settings(Some(settings), root, agent)?;
    let mirror = sources::mirror_path(root, Some(&source)).map_err(|error| error.to_string())?;
    let workspaces = settings.one_shot(&mirror, root, Arc::clone(store));
    let ready = || ready_to_merge(store, session);
    workspaces
        .reconcile_published(agent, workspace.as_ref(), &ready, returned)
        .map_err(|error| format!("{agent}'s branch to its collected work: {error}"))
}

/// The earlier task whose work an ephemeral objective task starts from
/// (`PostgresStore::objective_fork`): its id and its last checkpoint.
#[derive(Debug, Clone, serde::Deserialize)]
pub(crate) struct PriorWork {
    pub(crate) task: i64,
    pub(crate) commit: String,
    /// The task it is: the one the new task was reassigned from
    /// (`spawn_task_reassign`), not an objective's earlier task.
    #[serde(default)]
    pub(crate) reassign: bool,
}

/// Create `agent`'s branch at `prior`'s checkpoint and merge main into it,
/// before its first execution starts (nothing of the agent runs). A clean
/// merge is a recorded `base_merged` checkpoint; a conflict is merged into
/// the workspace, mounted for it, with markers where they show, the markers
/// committed so the branch carries them (a `base_merged` checkpoint naming
/// no file, so no later delivery calls it a clean merge), and the
/// workspace unmounted; a conflict markers cannot show leaves main's copies
/// as at any merge. Everything is recorded in `session` and published. A
/// retried Start finds the branch there (`from` is then ignored) and merges
/// again, which finds main in, or the same conflict still marked.
pub(crate) fn fork_from_prior(
    store: &Arc<PostgresStore>,
    root: &Path,
    agent: &str,
    session: &str,
    prior: &PriorWork,
) -> Result<Fork, String> {
    let settings = crate::config::WorkspaceSettings::from_env(root).map_err(|e| {
        format!(
            "fork {agent} from task #{}'s work {}: the workspace backend: {e}",
            prior.task, prior.commit
        )
    })?;
    fork_from_prior_with_settings(store, &settings, root, agent, session, prior)
}

pub(crate) fn fork_from_prior_with_settings(
    store: &Arc<PostgresStore>,
    settings: &crate::config::WorkspaceSettings,
    root: &Path,
    agent: &str,
    session: &str,
    prior: &PriorWork,
) -> Result<Fork, String> {
    let error = |what: &str, error: &dyn std::fmt::Display| {
        format!(
            "fork {agent} from task #{}'s work {}: {what}: {error}",
            prior.task, prior.commit
        )
    };
    let source = match store.agent_source(agent) {
        Ok(Some(Some(source))) => source,
        Ok(_) => return Ok(Fork::NoSource),
        Err(failure) => return Err(error("its mission source", &failure)),
    };
    let mirror = sources::mirror_path(root, Some(&source)).map_err(|e| error("mirror", &e))?;
    let workspaces = settings.one_shot(&mirror, root, Arc::clone(store));
    let routed = workspaces
        .routed_store(agent)
        .map_err(|e| error("workspace store", &e))?;
    if let Some(reason) =
        crate::rewrite_guard::why_old_d6(store, routed.d6_workspace(), &prior.commit)
            .map_err(|e| error("the commit map", &e))?
    {
        return Ok(Fork::Refused(reason));
    }
    if !workspaces
        .d6_prior_has_work(agent, &prior.commit)
        .map_err(|e| error("its base with main", &e))?
    {
        return Ok(Fork::NoWork);
    }
    let project = workspaces.project().to_string();
    let branch = BranchName::new(agent).map_err(|e| error("branch", &e))?;
    workspaces
        .ensure_branch(&branch, Some(&prior.commit))
        .map_err(|e| error("create the branch", &e))?;
    let merge = match workspaces
        .merge_main_clean(&branch)
        .map_err(|e| error("merge main", &e))?
    {
        BaseMerge::Current => Merge::Current,
        BaseMerge::Merged { commit, files } => Merge::Merged {
            commit: commit.as_str().to_string(),
            files,
        },
        BaseMerge::Conflicted { .. } => {
            let merge = marked_in_workspace(store, &workspaces, agent, session, prior)
                .map_err(|(what, why)| error(what, &why))?;
            if let Merge::Failed(why) | Merge::Busy(why) = &merge {
                return Err(error("merge main into the workspace", why));
            }
            merge
        }
    };
    let head = workspaces
        .branch_head(&branch)
        .ok()
        .flatten()
        .map_or_else(|| "-".to_string(), |commit| commit.as_str().to_string());
    record(store, &project, agent, session, &head, &merge)
        .map_err(|e| error("record the merge", &e))?;
    // The fork point (and its merge of main) reaches the source's
    // `spawn/<agent>` after its record, through this one-shot store. The
    // fork is durable in D6: a missing or unreachable source is said and
    // retried from the D6 head, never returned as the fork's error.
    if let Err(failure) = workspaces.publish_agent(agent) {
        eprintln!(
            "{}",
            error("publish the branch (retried from its D6 head)", &failure)
        );
    }
    Ok(Fork::Forked(merge))
}

/// Main merged into `agent`'s branch, which conflicts with it, in its
/// workspace mounted for the merge: markers where they show, committed so
/// the branch carries them (a `base_merged` checkpoint naming no file),
/// then unmounted. The merge, or what failed and why.
fn marked_in_workspace(
    store: &PostgresStore,
    workspaces: &sources::MissionWorkspaces,
    agent: &str,
    session: &str,
    prior: &PriorWork,
) -> Result<Merge, (&'static str, String)> {
    let branch = BranchName::new(agent).map_err(|e| ("branch", e.to_string()))?;
    let workspace = workspaces
        .mount(&branch)
        .map_err(|e| ("mount for the merge", e.to_string()))?;
    let merge = into_workspace_when_with(
        Some(workspace.clone()),
        workspaces,
        &|a| workspaces.main_copies(a),
        agent,
        &|| Ok(()),
    );
    let committed = if matches!(merge, Merge::Marked { .. }) {
        workspaces
            .commit(
                &workspace,
                &format!(
                    "spawn: main merged into the work of task #{}, its conflicts marked",
                    prior.task
                ),
            )
            .map_err(|e| ("commit the markers", e.to_string()))
    } else {
        Ok(Commit::Unchanged)
    };
    let unmounted = workspaces.unmount(&workspace);
    // A branch made again by that commit (objective 205) holds the
    // markers' checkpoint as a created one does.
    if let Commit::Created(commit) | Commit::Recreated { commit, .. } = committed? {
        let markers = Merge::Merged {
            commit: commit.as_str().to_string(),
            files: Vec::new(),
        };
        record(store, workspaces.project(), agent, session, "-", &markers)
            .map_err(|e| ("record the markers' checkpoint", e))?;
    }
    unmounted.map_err(|e| ("unmount", e.to_string()))?;
    Ok(merge)
}

/// What [`fork_from_prior`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Fork {
    /// The branch starts from the work, with main merged in as `Merge`.
    Forked(Merge),
    /// The commit holds no change of its own since its base with main (a
    /// checkpoint main already holds): nothing forked, the task starts
    /// from main.
    NoWork,
    /// The agent has no mission source on this host: nothing forked.
    NoSource,
    /// The commit is from before a history rewrite (objective 177; why):
    /// nothing forked, the task starts from main.
    Refused(String),
}

/// The head of `agent`'s branch on this host, if it has one: what a
/// Start finds after a fork that failed partway.
pub(crate) fn branch_head(store: &PostgresStore, root: &Path, agent: &str) -> Option<String> {
    let settings = sources::workspace_settings_readonly(root).ok()?;
    sources::agent_branch_head_with_settings(store, &settings, root, agent)
}

/// What a task is told when its fork from `prior`'s work kept failing
/// (`error`) and it starts without it: from the branch as far as the fork
/// got (`head`), or from main.
pub(crate) fn fork_failed_note(prior: &PriorWork, error: &str, head: Option<&str>) -> String {
    let opening = format!(
        "Spawn could not prepare your workspace from task #{}'s work (commit {}): {}.",
        prior.task,
        prior.commit,
        crate::deliver::one_line(error, 300)
    );
    match head {
        Some(head) => format!(
            "{opening} Your workspace holds that work as far as the preparation got (commit \
             {head}); the source's main is merged in at your start only where it merges \
             cleanly. Your brief's reports say what task #{} did.",
            prior.task
        ),
        None => format!(
            "{opening} Your workspace starts from the source's main; your brief's reports say \
             what task #{} did and found: use them, and do not redo what they established.",
            prior.task
        ),
    }
}

/// What a reassigned task whose branch the Bridge makes at `prior`'s last
/// checkpoint (a mission without a source) is told at its start.
pub(crate) fn reassign_note(prior: &PriorWork) -> String {
    format!(
        "This task was reassigned to you from task #{task}, whose worker stopped before it was \
         done. Your workspace already contains that worker's work (its last checkpoint, commit \
         {commit}): continue it; do not redo it.",
        task = prior.task,
        commit = prior.commit
    )
}

/// What a task forked from `prior`'s work is told at its start.
pub(crate) fn fork_note(prior: &PriorWork, merge: &Merge) -> String {
    let opening = format!(
        "Your workspace already contains task #{}'s work (its last checkpoint, commit {}), not \
         a fresh copy of main: continue it; do not redo it.",
        prior.task, prior.commit
    );
    let merged = match merge {
        Merge::Merged { files, .. } => format!(
            "The source's main was merged into it without a conflict; it changed {}. Re-read \
             those files before editing.",
            shown(files)
        ),
        Merge::Marked { files } => format!(
            "The source's main was merged into it, and these files carry conflict markers: {}. \
             {RESOLVE_MARKERS} Resolve them first.",
            files.join(", ")
        ),
        Merge::Unmarked { files, copied } => format!(
            "The source's main conflicts with it. {} Do that first.",
            unmarked_instructions(files, copied)
        ),
        Merge::Current | Merge::NotMounted | Merge::Busy(_) | Merge::Failed(_) => {
            "It already contains the source's main.".to_string()
        }
    };
    format!("{opening} {merged}")
}

/// The event that records `merge` in the agent's session, if it changed or
/// found anything. The keys make a repeat of the same merge or the same
/// conflict (the next delivery finding it pending) one record.
fn record(
    store: &PostgresStore,
    project: &str,
    agent: &str,
    session: &str,
    head: &str,
    merge: &Merge,
) -> Result<(), String> {
    let digest = |files: &[String]| sources::fnv(&files.join("\0"));
    let (key, kind) = match merge {
        Merge::Merged { commit, files } => (
            format!("commit:{commit}"),
            EventKind::ArtifactCommitted {
                reason: CheckpointReason::BaseMerged,
                artifact: ArtifactRef {
                    project: project.to_string(),
                    branch: BranchName::new(agent).map_err(|error| error.to_string())?,
                    commit: CommitId::new(commit.clone()).map_err(|error| error.to_string())?,
                },
                files: files.clone(),
            },
        ),
        Merge::Marked { files } => (
            format!("conflict-marked:{head}:{:016x}", digest(files)),
            EventKind::MergeConflicted {
                files: files.clone(),
                marked: true,
            },
        ),
        Merge::Unmarked { files, .. } => (
            format!("conflict:{head}:{:016x}", digest(files)),
            EventKind::MergeConflicted {
                files: files.clone(),
                marked: false,
            },
        ),
        Merge::Current | Merge::NotMounted | Merge::Busy(_) | Merge::Failed(_) => return Ok(()),
    };
    store
        .append(NewEvent {
            agent_id: AgentId::new(agent).map_err(|error| error.to_string())?,
            session_id: SessionId::new(session).map_err(|error| error.to_string())?,
            execution_id: None,
            source: Source::Bridge,
            source_event_id: Some(key),
            kind,
        })
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// How to resolve a conflict markers cannot show, for a worker that cannot
/// run git.
fn unmarked_instructions(files: &[String], copied: &[String]) -> String {
    let missing: Vec<&str> = files
        .iter()
        .filter(|file| !copied.contains(file))
        .map(String::as_str)
        .collect();
    let mut steps = Vec::new();
    if !copied.is_empty() {
        steps.push(format!(
            "make each of {} exactly main's version, which is copied to `{MAIN_COPIES}/<the same \
             path>` (copy it over yours)",
            copied.join(", ")
        ));
    }
    if !missing.is_empty() {
        steps.push(format!(
            "delete {} from your workspace: main does not have {}",
            missing.join(", "),
            if missing.len() == 1 { "it" } else { "them" }
        ));
    }
    format!(
        "These files conflict in a way conflict markers cannot show (a file deleted on one side \
         and changed on the other, a rename, or a binary file): {}. Nothing in your workspace was \
         changed. To resolve it: {}. Your own change to such a file is then lost: redo it on top \
         of main's version for a text file, or put it in a new file.",
        files.join(", "),
        steps.join("; then ")
    )
}

/// How to resolve markers.
const RESOLVE_MARKERS: &str = "Resolve them by editing the marked regions (<<<<<<< / ======= / \
     >>>>>>>), keeping both sides' intent and removing every marker; do not rewrite the files \
     from memory. The checkpoint after the last marker is gone records the merge, with main as \
     its second parent.";

impl Merge {
    /// Its name in a `conflict` verdict's record (`merge`): whether the
    /// worker got conflicts to resolve (`marked`, `unmarked`) or main could
    /// not go in, or went in cleanly (the others). The objective queue counts
    /// only the first kind as a failed attempt (`objectives::Outcome`).
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Merge::Current => "current",
            Merge::Merged { .. } => "merged",
            Merge::Marked { .. } => "marked",
            Merge::Unmarked { .. } => "unmarked",
            Merge::NotMounted => "not_mounted",
            Merge::Busy(_) => "busy",
            Merge::Failed(_) => "failed",
        }
    }
}

/// The note a `conflict` verdict sends back, after `merge` merged `main`
/// into the workspace.
pub(crate) fn conflict_note(main: &str, merge: &Merge) -> String {
    let opening = format!("Your work conflicts with the source's current main ({main}).");
    match merge {
        Merge::Marked { files } => format!(
            "{opening} Main is now merged into your workspace, and these files carry conflict \
             markers: {}. {RESOLVE_MARKERS} Then report again.",
            files.join(", ")
        ),
        Merge::Unmarked { files, copied } => format!(
            "{opening} {} Then report again.",
            unmarked_instructions(files, copied)
        ),
        Merge::Merged { files, .. } => format!(
            "{opening} Main has now been merged into your workspace without a conflict (it \
             changed {}). Check that your work still holds with those files, then report again.",
            shown(files)
        ),
        Merge::Current => format!(
            "{opening} Your workspace already holds main (any markers there are resolved). \
             Report again: your next checkpoint records the merge."
        ),
        Merge::NotMounted => format!(
            "{opening} Your workspace is not mounted on the integrator's host, so main could not \
             be merged into it. Once it is mounted again (your worker resumed), main is merged \
             into it if it merges cleanly; if not, your next report is sent back again with main \
             merged in and the conflicting regions marked, for you to resolve."
        ),
        Merge::Busy(why) => format!(
            "{opening} Main could not be merged into your workspace when your work was judged \
             ({why}): nothing in it was changed. Main is merged into it right before this note is \
             typed in, and what that merge did is said after this note. If your worker is \
             resumed instead, main is merged into it if it merges cleanly; if not, your next \
             report is sent back again with main merged in and the conflicting regions marked, \
             for you to resolve."
        ),
        Merge::Failed(error) => format!(
            "{opening} Merging main into your workspace failed ({error}). Report again: the next \
             verdict tries the merge again."
        ),
    }
}

/// The conflict review note for a task executed by a remote agent on a node
/// (AR-5C). Unlike a resident session, a remote task has no workspace
/// mounted on the integrator's host: the controller already folds the
/// source's current `main` into the remote revision base at dispatch
/// ([`crate::remote_main_sync::prepare_revision_base`]), and the dispatch
/// prompt carries the capped sync block naming the merged files and, for a
/// conflicted fold, the marked paths and the resolution instructions. The
/// local-workspace merge's `Merge::NotMounted` paragraph (which tells a
/// resident worker its pane will be resumed and main merged later) is
/// therefore stale and is replaced by the remote wording; every other merge
/// outcome keeps [`conflict_note`]'s text.
pub(crate) fn conflict_note_remote(main: &str, merge: &Merge) -> String {
    match merge {
        Merge::NotMounted => format!(
            "Your work conflicts with the source's current main ({main}). The integrator already \
             merged that main into the starting base of your remote revision: when the fold \
             conflicted, the dispatch prompt names the files carrying conflict markers and asks \
             you to resolve every marked region keeping both sides' intent, remove all markers, \
             run the build and tests, and commit the resolution as a new commit; when the fold \
             was clean, verify the merged result with the build and tests before you report \
             again."
        ),
        other => conflict_note(main, other),
    }
}

/// What a task's brief says about `merge`, done right before the task was
/// typed in, and about the clean merges recorded since the worker was last
/// typed a delivery (`untold`: the files they changed,
/// [`PostgresStore::untold_merges`]). A delivery refused before typing
/// (a pane not ready) is retried, and the retry's merge finds main already
/// in: what the first one merged is told from its record. Nothing when no
/// merge is untold.
pub(crate) fn delivery_note(merge: &Merge, untold: &[String]) -> Option<String> {
    let opening = "Before this task, the source's main was merged into your workspace";
    let clean = |files: &[String]| {
        let mut files: Vec<String> = untold.iter().chain(files).cloned().collect();
        files.sort();
        files.dedup();
        format!(
            "{opening}, without a conflict; it changed {}. Re-read those files before editing.",
            shown(&files)
        )
    };
    match merge {
        Merge::Merged { files, .. } => Some(clean(files)),
        Merge::Marked { files } => Some(format!(
            "{opening}, and these files carry conflict markers: {}. {RESOLVE_MARKERS} Resolve \
             them first.",
            files.join(", ")
        )),
        Merge::Unmarked { files, copied } => Some(format!(
            "{opening}, but it conflicts with your branch. {} Do that first.",
            unmarked_instructions(files, copied)
        )),
        Merge::Current | Merge::NotMounted | Merge::Busy(_) | Merge::Failed(_) => {
            (!untold.is_empty()).then(|| clean(&[]))
        }
    }
}

fn shown(files: &[String]) -> String {
    if files.is_empty() {
        "no file".to_string()
    } else {
        files.join(", ")
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::{Merge, conflict_note, delivery_note, into_workspace_when};

    use spawn_core::id::{BranchName, WorkspaceId};

    use spawn_core::port::{Commit, WorkspaceStore};

    use std::path::{Path, PathBuf};

    use std::sync::Arc;

    type TestD6Store = spawn_host::d6_workspace::D6Workspace<spawn_host::workspace::DynRefLedger>;

    fn materialize_tree_dir(
        cas: &spawn_host::CasMerkleStore,
        tree: &spawn_cas::Digest,
        dir: &Path,
    ) {
        std::fs::create_dir_all(dir).expect("mkdir stage");
        let flat = cas.flatten_tree(tree).expect("flatten_tree");
        for (rel_bytes, entry) in flat {
            let rel = std::str::from_utf8(&rel_bytes).expect("utf8 path");
            let dest = dir.join(rel);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent).expect("mkdir parent");
            }
            if let Some(blob_digest) = entry.digest() {
                let bytes = cas.cas().read_blob(&blob_digest).expect("read blob");
                std::fs::write(&dest, bytes).expect("write stage file");
            }
        }
    }

    fn stage_tree_dir(cas: &spawn_host::CasMerkleStore, dir: &Path) -> spawn_cas::Digest {
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(dir).expect("read dir") {
            let entry = entry.expect("entry");
            let name_bytes = entry.file_name().as_encoded_bytes().to_vec();
            let path = entry.path();
            if entry.metadata().expect("meta").is_dir() {
                let sub = stage_tree_dir(cas, &path);
                entries.push(spawn_cas::TreeEntry::dir(name_bytes, &sub));
            } else {
                let bytes = std::fs::read(&path).expect("read blob");
                let (digest, size) = cas.put_bytes_blob(&bytes).expect("put blob");
                entries.push(spawn_cas::TreeEntry::file(name_bytes, &digest, size));
            }
        }
        cas.put_tree_cached(&spawn_cas::Tree::from_entries(entries).expect("tree"))
            .expect("put tree")
    }

    fn seed_main_snapshot(store: &TestD6Store) {
        let cas = store.store();
        let (b1, s1) = cas
            .put_bytes_blob(b"one\ntwo\nthree\n")
            .expect("blob readme");
        let (b2, s2) = cas.put_bytes_blob(b"notes\n").expect("blob notes");
        let tree = cas
            .put_tree_cached(
                &spawn_cas::Tree::from_entries(vec![
                    spawn_cas::TreeEntry::file(b"README.md".to_vec(), &b1, s1),
                    spawn_cas::TreeEntry::file(b"notes.txt".to_vec(), &b2, s2),
                ])
                .expect("tree"),
            )
            .expect("put tree");
        let body =
            spawn_host::format_commit_body("t <t@t> 1000 +0000", "t <t@t> 1000 +0000", "base\n");
        let snap = spawn_cas::Snapshot {
            tree,
            parents: Vec::new(),
            commit_body: body,
        };
        let snap_id = cas.cas().put_merkle_snapshot(&snap).expect("put snap");
        store
            .land_main_snapshot(None, &snap_id, None, "seed main")
            .expect("land main");
    }

    /// A D6 workspace store with README.md and notes.txt on main:
    /// `(base, source, root, mirror, store)`. The first element is a
    /// [`crate::sources::test_scratch::ScratchBase`]: at the end of the
    /// owning test scope its `Drop` joins detached export-retry actors rooted
    /// under the base and removes the tree, so a retry actor that recreates a
    /// `host/` leaf after the test's own cleanup cannot survive the gate's
    /// TMPDIR scan. Every caller keeps binding `base` and using it as a path.
    fn world(
        db: Option<&Db>,
        tag: &str,
    ) -> (
        crate::sources::test_scratch::ScratchBase,
        String,
        PathBuf,
        PathBuf,
        Arc<TestD6Store>,
    ) {
        let base = std::env::temp_dir().join(format!("spawn-merge-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("base");
        let source = base.join("source.git").to_string_lossy().into_owned();
        let root = base.join("host");
        spawn_host::claim_root(&root, spawn_host::WorkspaceBackend::D6).expect("claim d6");
        let mirror = crate::sources::mirror_path(&root, Some(&source)).expect("mirror");
        let cas = Arc::new(spawn_host::CasMerkleStore::open(root.join(".d6/cas")).expect("cas"));
        let ledger: spawn_host::workspace::DynRefLedger = match db {
            Some(db) => Arc::new(crate::sources::PostgresRefLedger::new(db.store.clone())),
            None => Arc::new(spawn_host::InMemoryRefLedger::default()),
        };
        let store = Arc::new(spawn_host::d6_workspace::D6Workspace::<
            spawn_host::workspace::DynRefLedger,
        >::new(
            mirror.to_string_lossy().into_owned(),
            &root,
            cas,
            Arc::new(ledger),
            spawn_host::DEFAULT_MAX_FILE_BYTES,
        ));
        seed_main_snapshot(&store);
        (
            crate::sources::test_scratch::ScratchBase::wrap(base),
            source,
            root,
            mirror,
            store,
        )
    }

    fn setup_accepted_land_task(
        store: &spawn_postgres::PostgresStore,
        project: &str,
        base_oid: &str,
        candidate_oid: &str,
        tag: i64,
    ) -> i64 {
        let mission = store
            .mission_add(
                &format!("D6 main moves {tag}"),
                &serde_json::json!([format!("/tmp/main-moves-{tag}.git")]),
                "human",
            )
            .expect("add landing mission");
        store
            .mission_configure(mission, Some("/scenarios"), "gate", None, None, &[])
            .expect("configure landing mission");
        let task = store
            .task_assign(
                mission,
                "ephemeral",
                &format!("w_land_{tag}"),
                "land work",
                "default",
            )
            .expect("assign landing task");
        store.task_delivered(task, 1).expect("delivered");
        assert!(store.task_reported(task, "done").expect("reported"));
        store
            .integrator_record(&serde_json::json!({
                "type": "task.gated",
                "id": task,
                "revision": 0,
                "verdict": "accepted",
                "base": base_oid,
                "candidate": candidate_oid,
                "project": project,
            }))
            .expect("accepted verdict");
        task
    }

    /// Main moves on the D6 store by `change`; main's new commit OID.
    fn main_moves(
        db: Option<&Db>,
        base: &Path,
        store: &TestD6Store,
        change: impl Fn(&Path),
    ) -> String {
        static NEXT_AT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(2_000);
        let at_ms = NEXT_AT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let prev = store.main_snapshot().expect("main").expect("main exists");
        let stage = base.join(format!("main-stage-{at_ms}"));
        let _ = std::fs::remove_dir_all(&stage);
        materialize_tree_dir(store.store(), &prev.tree, &stage);
        change(&stage);
        let next_tree = stage_tree_dir(store.store(), &stage);
        let _ = std::fs::remove_dir_all(&stage);
        let author = format!("t <t@t> {} +0000", at_ms / 1000);
        let body = spawn_host::format_commit_body(&author, &author, "main moves\n");
        let parents = [prev.id.clone()];
        let snap = spawn_cas::Snapshot {
            tree: next_tree.clone(),
            parents: parents.to_vec(),
            commit_body: body,
        };
        let cas = store.store();
        let snap_id = cas.cas().put_merkle_snapshot(&snap).expect("put snap");
        let git_oid = cas
            .project_snapshot_oid(&snap, &[prev.git_oid])
            .expect("project oid");
        cas.cas().sync_store().expect("sync store");
        store
            .ledger()
            .record_snapshot(
                &snap_id,
                &git_oid,
                &next_tree,
                &parents,
                store.project_name(),
                at_ms,
            )
            .expect("record snapshot");
        let task_id = match db {
            Some(db) => setup_accepted_land_task(
                &db.store,
                store.project_name(),
                &prev.git_oid.to_hex(),
                &git_oid.to_hex(),
                at_ms,
            ),
            None => at_ms,
        };
        store
            .land_main_snapshot(Some(&prev.id), &snap_id, Some(task_id), "main moves")
            .expect("land main");
        git_oid.to_hex()
    }

    /// `agent`'s branch with one checkpoint by `work`, mounted.
    fn agent_with_work(store: &TestD6Store, agent: &str, work: impl Fn(&Path)) -> WorkspaceId {
        let branch = BranchName::new(agent).expect("valid branch");
        store.ensure_branch(&branch, None).expect("branch");
        let workspace = store.mount(&branch).expect("mount");
        work(Path::new(workspace.path()));
        assert!(matches!(
            store.commit(&workspace, "work").expect("commit"),
            Commit::Created(_)
        ));
        workspace
    }

    fn head(store: &TestD6Store, agent: &str) -> String {
        if agent == "main" {
            return store
                .main_snapshot()
                .expect("main")
                .expect("main present")
                .git_oid
                .to_hex();
        }
        let branch = BranchName::new(agent).expect("branch");
        store
            .branch_head(&branch)
            .expect("head")
            .expect("present")
            .as_str()
            .to_string()
    }

    fn branch_exists(store: &TestD6Store, agent: &str) -> bool {
        let branch = BranchName::new(agent).expect("branch");
        store
            .branch_snapshot(branch.as_str())
            .expect("snap")
            .is_some()
    }

    fn snapshot_tree(store: &TestD6Store, commit: &str) -> spawn_cas::Digest {
        store.resolve_snapshot(commit).expect("resolve").tree
    }

    /// Facts of a live worker idle at its prompt: its turn stopped, judged
    /// on its latest fact, nothing in flight.
    fn idle_worker() -> crate::dispatch::Facts {
        use spawn_core::event::SessionSeq;
        use spawn_core::observation::{Ambiguity, Confidence, Observation, SemanticState};
        let mut facts: crate::dispatch::Facts = serde_json::from_value(serde_json::json!({
            "session_id": "session_worker_a",
            "agent_id": "agent_worker_a",
            "live": true,
            "execution_id": "exec_5",
            "evidence_seq": 9,
            "turn_ended": true,
        }))
        .expect("facts");
        let mut observation = Observation::basic(
            SemanticState::Waiting,
            None,
            SessionSeq(9),
            Confidence::new(0.9).expect("valid"),
            "jev",
        );
        observation.ambiguity = Some(Ambiguity::TurnStoppedIdle);
        facts.observation = Some(observation);
        facts
    }

    /// Issue #7: main is merged into a workspace only while its agent is
    /// idle, by the rule a revision is typed in: nothing in flight in the
    /// session, no stop under way, and a live worker stopped at its prompt
    /// on its latest fact. A session with no execution has no turn.
    #[test]
    fn main_is_merged_only_into_an_idle_worker() {
        use super::may_merge;
        let idle = idle_worker();
        assert_eq!(may_merge(Some(&idle)), Ok(()));

        let mut typing = idle_worker();
        typing.command_state = crate::dispatch::DispatchCommandState::Open;
        assert!(may_merge(Some(&typing)).is_err(), "an input in flight");

        let mut working = idle_worker();
        working.evidence_seq = Some(12);
        assert!(
            may_merge(Some(&working)).is_err(),
            "a fact newer than the idle judgement: a turn may be running"
        );

        let mut running = idle_worker();
        if let Some(observation) = running.observation.as_mut() {
            observation.ambiguity = None;
            observation.state = spawn_core::observation::SemanticState::Working;
        }
        assert!(may_merge(Some(&running)).is_err(), "judged working");

        let mut stopping = idle_worker();
        stopping.stops = vec![crate::dispatch::StopSent {
            id: 3,
            key: "retire-x".to_string(),
            principal: "spawn-dispatch".to_string(),
            action: "stop".to_string(),
            created_at_ms: 1,
            finished_at_ms: Some(2),
            succeeded: Some(false),
            error: Some("pane gone".to_string()),
        }];
        assert!(may_merge(Some(&stopping)).is_err(), "a stop under way");

        let mut ended = idle_worker();
        ended.live = false;
        ended.observation = None;
        assert_eq!(may_merge(Some(&ended)), Ok(()), "no execution runs");
        ended.command_state = crate::dispatch::DispatchCommandState::Open;
        assert!(may_merge(Some(&ended)).is_err(), "a resume in flight");

        assert!(may_merge(None).is_err(), "no facts: not known idle");
    }

    /// Issue #7: a merge whose agent is found busy right before it would
    /// write changes nothing (no merge commit, no file of main's), and the
    /// conflict note says main comes with the revision; once the agent is
    /// idle, the same call merges.
    #[test]
    fn a_merge_found_busy_changes_nothing_and_says_when_main_comes() {
        let (base, _source, root, mirror, store) = world(None, "busy");
        let agent = "agent_busy";
        agent_with_work(&store, agent, |directory| {
            std::fs::write(directory.join("work.txt"), "mine\n").expect("write");
        });
        let before = head(&store, agent);
        let main = main_moves(None, &base, &store, |clone| {
            std::fs::write(clone.join("added.txt"), "from main\n").expect("write");
        });
        let merge = into_workspace_when(&*store, &mirror, &root, agent, &|| {
            Err("its worker is not idle at its prompt (a turn may be running)".to_string())
        });
        let Merge::Busy(why) = &merge else {
            panic!("the merge waits: {merge:?}");
        };
        assert!(why.contains("not idle"), "{why}");
        assert_eq!(head(&store, agent), before, "no merge commit");
        assert!(!root.join(agent).join("added.txt").exists());
        let note = conflict_note(&main, &merge);
        assert!(
            note.contains("nothing in it was changed")
                && note.contains("right before this note is typed in")
                && note.contains("not idle"),
            "{note}"
        );
        assert_eq!(delivery_note(&merge, &[]), None);

        // Idle now: the merge happens.
        assert!(matches!(
            into_workspace_when(&*store, &mirror, &root, agent, &|| Ok(())),
            Merge::Merged { .. }
        ));
        assert!(root.join(agent).join("added.txt").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A schema of its own in the test database, dropped afterwards.
    struct Db {
        store: std::sync::Arc<spawn_postgres::PostgresStore>,
        url: String,
        schema: spawn_postgres::testing::TestSchema,
    }

    impl Db {
        fn new(case: &str) -> Self {
            // Dropped after the store (declared after it), when the test passes (P19).
            let schema = spawn_postgres::testing::TestSchema::new(case);
            let url = schema.url().to_string();
            let store = spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .expect("connect");
            Self {
                store: std::sync::Arc::new(store),
                url,
                schema,
            }
        }

        /// A task on a mission whose source is `source`: its agent and
        /// session, with one event, so the session has facts.
        fn task_on(&self, source: &str, label: &str) -> (String, String) {
            use spawn_core::event::{EventKind, NewEvent, Source};
            use spawn_core::id::{AgentId, SessionId};
            use spawn_core::port::EventLog;
            let mission = self
                .store
                .mission_add(label, &serde_json::json!([source]), "human")
                .expect("mission");
            let task = self
                .store
                .task_assign(mission, "ephemeral", label, "brief", "default")
                .expect("task");
            let mut client =
                postgres::Client::connect(&self.url, postgres::NoTls).expect("connection");
            client
                .batch_execute(&format!("set search_path to {}", self.schema))
                .expect("schema");
            let row = client
                .query_one(
                    "select agent_id, session_id from mission_tasks where id = $1",
                    &[&task],
                )
                .expect("the task");
            let (agent, session): (String, String) = (row.get(0), row.get(1));
            self.store
                .append(NewEvent {
                    agent_id: AgentId::new(agent.clone()).expect("agent"),
                    session_id: SessionId::new(session.clone()).expect("session"),
                    execution_id: None,
                    source: Source::Observer,
                    source_event_id: None,
                    kind: EventKind::MessageReceived {},
                })
                .expect("an event");
            (agent, session)
        }
    }

    /// An objective mission on `source` whose resident holds objective 9,
    /// and two tasks of objective 7: the first, ephemeral, did `work` on its
    /// branch (one recorded checkpoint) and yielded its slot; the second,
    /// ephemeral too, is assigned now. `(first, second)` as
    /// `(task, agent, session)`, and the mission.
    #[allow(clippy::type_complexity)]
    fn reassigned(
        db: &Db,
        store: &TestD6Store,
        source: &str,
        work: impl Fn(&Path),
    ) -> ((i64, String, String), (i64, String, String), i64) {
        use spawn_core::event::{ArtifactRef, CheckpointReason, EventKind, NewEvent, Source};
        use spawn_core::id::{AgentId, CommitId, SessionId};
        use spawn_core::port::EventLog;
        db.store
            .resident_propose("rf", "objectives")
            .expect("propose");
        db.store.resident_approve("rf").expect("approve");
        let mission = db
            .store
            .mission_add("fork", &serde_json::json!([source]), "human")
            .expect("mission");
        db.store
            .mission_configure(
                mission,
                Some("/nowhere/scenarios"),
                "gate",
                None,
                Some(&serde_json::json!({"backlog": "/nowhere", "resident": "rf",
                                          "workers": 3})),
                &[],
            )
            .expect("configure");
        let task = |objective: i32| {
            let id = db
                .store
                .objective_assign(mission, objective, None, "brief")
                .expect("assign");
            let mut client =
                postgres::Client::connect(&db.url, postgres::NoTls).expect("connection");
            client
                .batch_execute(&format!("set search_path to {}", db.schema))
                .expect("schema");
            let row = client
                .query_one(
                    "select agent_id, session_id from mission_tasks where id = $1",
                    &[&id],
                )
                .expect("the task");
            (id, row.get::<_, String>(0), row.get::<_, String>(1))
        };
        let _resident = task(9);
        let first = task(7);
        let workspace = agent_with_work(store, &first.1, work);
        store.unmount(&workspace).expect("its execution ended");
        db.store
            .append(NewEvent {
                agent_id: AgentId::new(first.1.clone()).expect("agent"),
                session_id: SessionId::new(first.2.clone()).expect("session"),
                execution_id: None,
                source: Source::Bridge,
                source_event_id: None,
                kind: EventKind::ArtifactCommitted {
                    reason: CheckpointReason::ToolCompleted,
                    artifact: ArtifactRef {
                        project: "missions".to_string(),
                        branch: BranchName::new(first.1.clone()).expect("branch"),
                        commit: CommitId::new(head(store, &first.1)).expect("commit"),
                    },
                    files: vec!["work".to_string()],
                },
            })
            .expect("its checkpoint");
        db.store
            .integrator_record(&serde_json::json!({"type": "task.cancelled", "id": first.0,
                                                    "yielded": true}))
            .expect("it yields");
        let second = task(7);
        (first, second, mission)
    }

    /// The Start the dispatcher sends for `task`'s first delivery.
    fn start(task: &(i64, String, String)) -> crate::dispatch::Order {
        crate::dispatch::Order {
            agent_id: task.1.clone(),
            session_id: task.2.clone(),
            key: format!("deliver-{}-0", task.0),
            action: spawn_core::command::CommandAction::Start {
                engine: "claude".to_string(),
                prompt: "the task".to_string(),
                parent_session_id: None,
                from: None,
                model: None,
                charter: None,
                model_label: None,
            },
            task: Some(task.0),
        }
    }

    fn prompt(order: &crate::dispatch::Order) -> &str {
        let spawn_core::command::CommandAction::Start { prompt, .. } = &order.action else {
            panic!("a start");
        };
        prompt
    }

    fn show(store: &TestD6Store, commit: &str, file: &str) -> Option<String> {
        let snap = store.resolve_snapshot(commit).ok()?;
        let flat = store.store().flatten_tree(&snap.tree).ok()?;
        let entry = flat.get(file.as_bytes())?;
        let digest = entry.digest()?;
        let bytes = store.store().cas().read_blob(&digest).ok()?;
        let text = String::from_utf8(bytes).ok()?;
        Some(text.trim_end_matches('\n').to_string())
    }

    /// The prior-work fork: a re-assigned objective's ephemeral task starts
    /// from the work its yielded predecessor left, with main merged in
    /// cleanly, recorded and said in the Start's prompt; a task of an
    /// objective with no earlier work forks from main at its Start, as
    /// before (no branch made, the prompt unchanged).
    #[test]
    fn a_reassigned_task_starts_from_the_work_its_predecessor_left() {
        let db = Db::new("prior_fork");
        let (base, source, root, _mirror, store) = world(Some(&db), "prior-fork");
        let (first, second, mission) = reassigned(&db, &store, &source, |directory| {
            std::fs::write(directory.join("work.txt"), "half of it\n").expect("write");
        });
        let checkpoint = head(&store, &first.1);
        main_moves(Some(&db), &base, &store, |clone| {
            std::fs::write(clone.join("added.txt"), "from main\n").expect("write");
        });
        let mut order = start(&second);
        let line = crate::dispatch::fork_before(&db.store, &root, &mut order)
            .expect("the fork")
            .expect("it forked");
        assert!(
            line.contains(&format!("task #{}'s work {checkpoint}", first.0)),
            "{line}"
        );
        let forked = head(&store, &second.1);
        assert_eq!(
            show(&store, &forked, "work.txt").as_deref(),
            Some("half of it")
        );
        assert_eq!(
            show(&store, &forked, "added.txt").as_deref(),
            Some("from main")
        );
        assert_eq!(
            db.store
                .latest_checkpoint(&second.1)
                .expect("checkpoint")
                .as_deref(),
            Some(forked.as_str()),
            "the merge is recorded"
        );
        let told = prompt(&order);
        assert!(told.starts_with("the task\n\n"), "{told}");
        assert!(
            told.contains(&format!(
                "Your workspace already contains task #{}'s work (its last checkpoint, commit \
                 {checkpoint}), not a fresh copy of main: continue it",
                first.0
            )) && told.contains("without a conflict; it changed added.txt"),
            "{told}"
        );

        // Another objective, never tried: nothing.
        let fresh = db
            .store
            .objective_assign(mission, 8, None, "brief")
            .expect("assign");
        let (agent, session) = {
            let mut client =
                postgres::Client::connect(&db.url, postgres::NoTls).expect("connection");
            client
                .batch_execute(&format!("set search_path to {}", db.schema))
                .expect("schema");
            let row = client
                .query_one(
                    "select agent_id, session_id from mission_tasks where id = $1",
                    &[&fresh],
                )
                .expect("the task");
            (row.get::<_, String>(0), row.get::<_, String>(1))
        };
        let mut order = start(&(fresh, agent.clone(), session));
        assert_eq!(
            crate::dispatch::fork_before(&db.store, &root, &mut order).expect("no fork"),
            None
        );
        assert_eq!(prompt(&order), "the task");
        assert!(
            !branch_exists(&store, &agent),
            "its branch forks from main at the Start"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The prior-work fork when main conflicts with the work: the markers
    /// are written and committed, the Start's prompt names the files, the
    /// Start's own merge and mount keep them, and the checkpoint that
    /// resolves them records the merge with main as its second parent.
    #[test]
    fn a_reassigned_task_gets_main_with_its_conflicts_marked() {
        let db = Db::new("prior_fork_conflict");
        let (base, source, root, _mirror, store) = world(Some(&db), "prior-fork-conflict");
        let (first, second, _) = reassigned(&db, &store, &source, |directory| {
            std::fs::write(directory.join("README.md"), "one\ntwo (work)\nthree\n").expect("write");
        });
        let main = main_moves(Some(&db), &base, &store, |clone| {
            std::fs::write(clone.join("README.md"), "one\ntwo (main)\nthree\n").expect("write");
        });
        let mut order = start(&second);
        crate::dispatch::fork_before(&db.store, &root, &mut order)
            .expect("the fork")
            .expect("it forked");
        let told = prompt(&order);
        assert!(
            told.contains(&format!("already contains task #{}'s work", first.0))
                && told.contains("these files carry conflict markers: README.md")
                && told.contains("Resolve them first"),
            "{told}"
        );
        let forked = head(&store, &second.1);
        let readme = show(&store, &forked, "README.md").expect("README.md");
        assert!(
            readme.contains("<<<<<<<") && readme.contains("two (work)"),
            "{readme}"
        );
        assert!(store.has_pending_merge(&second.1));
        assert!(!root.join(&second.1).exists(), "unmounted until its Start");
        assert_eq!(
            db.store
                .latest_checkpoint(&second.1)
                .expect("checkpoint")
                .as_deref(),
            Some(forked.as_str()),
            "the markers' checkpoint is recorded"
        );

        // The Bridge's Start: its clean merge finds the conflict, its mount
        // keeps the markers and the pending merge.
        let branch = BranchName::new(second.1.clone()).expect("branch");
        assert!(matches!(
            store.merge_main_clean(&branch).expect("the start's merge"),
            spawn_core::port::BaseMerge::Conflicted { .. }
        ));
        let workspace = store.mount(&branch).expect("the start's mount");
        let directory = Path::new(workspace.path());
        let mounted = std::fs::read_to_string(directory.join("README.md")).expect("read");
        assert!(mounted.contains("<<<<<<<"), "{mounted}");
        assert!(store.has_pending_merge(&second.1));
        // The worker resolves them.
        std::fs::write(directory.join("README.md"), "one\ntwo (both)\nthree\n").expect("write");
        assert!(matches!(
            store.commit(&workspace, "resolved").expect("commit"),
            Commit::Created(_)
        ));
        let head_snap = store
            .branch_snapshot(branch.as_str())
            .expect("branch snap")
            .expect("branch exists");
        let main_snap = store.resolve_snapshot(&main).expect("main snap");
        assert_eq!(
            head_snap.parents.last(),
            Some(&main_snap.id),
            "main is the second parent: {:?}",
            head_snap.parents
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A checkpoint `commit` recorded in `task`'s session, with `reason`
    /// and, for a set-aside, its key.
    fn checkpoint_record(
        db: &Db,
        task: &(i64, String, String),
        commit: &str,
        reason: spawn_core::event::CheckpointReason,
        key: Option<String>,
    ) {
        use spawn_core::event::{ArtifactRef, EventKind, NewEvent, Source};
        use spawn_core::id::{AgentId, CommitId, SessionId};
        use spawn_core::port::EventLog;
        db.store
            .append(NewEvent {
                agent_id: AgentId::new(task.1.clone()).expect("agent"),
                session_id: SessionId::new(task.2.clone()).expect("session"),
                execution_id: None,
                source: Source::Bridge,
                source_event_id: key,
                kind: EventKind::ArtifactCommitted {
                    reason,
                    artifact: ArtifactRef {
                        project: "missions".to_string(),
                        branch: BranchName::new(task.1.clone()).expect("branch"),
                        commit: CommitId::new(commit.to_string()).expect("commit"),
                    },
                    files: Vec::new(),
                },
            })
            .expect("a checkpoint");
    }

    fn assigned(db: &Db, mission: i64, objective: i32) -> (i64, String, String) {
        let id = db
            .store
            .objective_assign(mission, objective, None, "brief")
            .expect("assign");
        let mut client = postgres::Client::connect(&db.url, postgres::NoTls).expect("connection");
        client
            .batch_execute(&format!("set search_path to {}", db.schema))
            .expect("schema");
        let row = client
            .query_one(
                "select agent_id, session_id from mission_tasks where id = $1",
                &[&id],
            )
            .expect("the task");
        (id, row.get(0), row.get(1))
    }

    /// rev-e on a114a9e: a resident predecessor. Its window ends at its
    /// task's set-aside, so the checkpoint picked is its work, not the
    /// set-aside nor the merge of main recorded on top of it for its next
    /// delivery (whose tree is main: objective 55's task 149). A resident
    /// checkpoint main already holds is no work: the task starts from main.
    #[test]
    fn a_resident_predecessors_work_is_its_checkpoint_before_its_set_aside() {
        use spawn_core::event::CheckpointReason;
        let db = Db::new("prior_fork_resident");
        let (base, source, root, _mirror, store) = world(Some(&db), "prior-fork-resident");
        db.store
            .resident_propose("rr", "objectives")
            .expect("propose");
        db.store.resident_approve("rr").expect("approve");
        let mission = db
            .store
            .mission_add("fork", &serde_json::json!([source]), "human")
            .expect("mission");
        db.store
            .mission_configure(
                mission,
                Some("/nowhere/scenarios"),
                "gate",
                None,
                Some(&serde_json::json!({"backlog": "/nowhere", "resident": "rr",
                                          "workers": 3})),
                &[],
            )
            .expect("configure");
        // The resident's task for objective 7 works, then yields; its work
        // is set aside and main merged on top for its next task.
        let first = assigned(&db, mission, 7);
        let workspace = agent_with_work(&store, &first.1, |directory| {
            std::fs::write(directory.join("work.txt"), "the resident's\n").expect("write");
        });
        store.unmount(&workspace).expect("unmount");
        let work = head(&store, &first.1);
        checkpoint_record(&db, &first, &work, CheckpointReason::ToolCompleted, None);
        db.store
            .integrator_record(&serde_json::json!({"type": "task.cancelled", "id": first.0,
                                                    "yielded": true}))
            .expect("it yields");
        let main = head(&store, "main");
        checkpoint_record(
            &db,
            &first,
            &"5".repeat(40),
            CheckpointReason::SetAside,
            Some(format!("set-aside:{}", first.0)),
        );
        checkpoint_record(&db, &first, &main, CheckpointReason::BaseMerged, None);
        let _resident = assigned(&db, mission, 9);
        let second = assigned(&db, mission, 7);
        assert_ne!(second.1, first.1, "an ephemeral worker");
        assert_eq!(
            db.store.objective_fork(second.0).expect("fork"),
            serde_json::json!({"task": first.0, "commit": work})
        );
        let mut order = start(&second);
        crate::dispatch::fork_before(&db.store, &root, &mut order)
            .expect("the fork")
            .expect("it forked");
        assert_eq!(
            show(&store, &head(&store, &second.1), "work.txt").as_deref(),
            Some("the resident's")
        );

        // Objective 8's earlier task recorded a checkpoint main already
        // holds: no work, so its next task starts from main.
        let third = assigned(&db, mission, 8);
        checkpoint_record(&db, &third, &main, CheckpointReason::ToolCompleted, None);
        db.store
            .integrator_record(&serde_json::json!({"type": "task.cancelled", "id": third.0,
                                                    "yielded": true}))
            .expect("it yields");
        let fourth = assigned(&db, mission, 8);
        assert_eq!(
            db.store.objective_fork(fourth.0).expect("fork")["task"],
            third.0,
            "the query picks it; D6 finds no work in it"
        );
        let mut order = start(&fourth);
        let line = crate::dispatch::fork_before(&db.store, &root, &mut order)
            .expect("no fork")
            .expect("said");
        assert!(line.contains("holds nothing main lacks"), "{line}");
        assert_eq!(
            prompt(&order),
            format!(
                "the task\n\nTask #{}'s last checkpoint (commit {main}) holds nothing the \
                 source's main lacks: its work is already in main, and your workspace starts \
                 from main.",
                third.0
            ),
            "the brief's mention of that checkpoint does not send it looking"
        );
        assert!(
            !branch_exists(&store, &fourth.1),
            "its branch forks from main at the Start"
        );
        // Objective 177: after a history rewrite, the work by its new commit.
        fork_reads_the_rewritten_work(&db, second.0, first.0, &work);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `task`'s fork reads `prior`'s `work` by its new commit once the commit
    /// map names it rewritten (objective 177).
    fn fork_reads_the_rewritten_work(db: &Db, task: i64, prior: i64, work: &str) {
        let rewritten = "7".repeat(40);
        db.store
            .commit_map_load(&[(work.to_string(), Some(rewritten.clone()))])
            .expect("the map");
        assert_eq!(
            db.store.objective_fork(task).expect("fork"),
            serde_json::json!({"task": prior, "commit": rewritten})
        );
    }

    /// Objective 177: a commit from before a history rewrite is never
    /// written into a ref. The fork of a predecessor's work the commit map
    /// names dropped is refused (twice, no branch made, the task starting
    /// from main, its prompt saying why), and a cancelled task's set-aside
    /// to a dropped start sets the work aside to the branch's base with main
    /// (main's tree) instead. Each writer's refusal is one alert.
    #[test]
    fn a_commit_from_before_the_rewrite_is_never_written_into_a_ref() {
        use crate::set_aside::{Done, set_aside};
        let db = Db::new("rewrite_writers");
        let (base, source, root, _mirror, store) = world(Some(&db), "rewrite-writers");
        let (first, second, _) = reassigned(&db, &store, &source, |directory| {
            std::fs::write(directory.join("work.txt"), "before the rewrite\n").expect("write");
        });
        let work = head(&store, &first.1);
        db.store
            .commit_map_load(&[(work.clone(), None)])
            .expect("the map drops it");
        for _ in 0..2 {
            let mut order = start(&second);
            let line = crate::dispatch::fork_before_within(&db.store, &root, &mut order, 3_600_000)
                .expect("not held")
                .expect("said");
            assert!(line.contains("refused"), "{line}");
            assert!(
                prompt(&order).contains(&format!(
                    "Task #{}'s last checkpoint (commit {work}) is not continued: the commit \
                     {work} was dropped by the history rewrite. Your workspace starts from main.",
                    first.0
                )),
                "{}",
                prompt(&order)
            );
        }
        assert!(
            !branch_exists(&store, &second.1),
            "no branch made: it forks from main at the Start"
        );

        let (agent, session) = db.task_on(&source, "rewrite-aside");
        let workspace = agent_with_work(&store, &agent, |directory| {
            std::fs::write(directory.join("aside.txt"), "cancelled\n").expect("write");
        });
        store.unmount(&workspace).expect("its execution ended");
        let cancelled = crate::deliver::Cancelled {
            id: 7,
            mission_id: 1,
            agent_id: agent.clone(),
            session_id: session.clone(),
            start: Some(work.clone()),
            set_aside: None,
            told: false,
            closed_by: Some("task.cancelled".to_string()),
            reason: None,
            yielded: false,
            yield_reason: None,
            reassigned_as: None,
            reassigned_to_session: None,
        };
        let done = set_aside(&db.store, &root, &cancelled).expect("set aside");
        assert!(matches!(done, Done::SetAside { .. }), "{done:?}");
        assert_eq!(
            snapshot_tree(&store, &head(&store, &agent)),
            snapshot_tree(&store, &head(&store, "main")),
            "set aside to main's tree, never the dropped start's"
        );

        let mut client = postgres::Client::connect(&db.url, postgres::NoTls).expect("connection");
        client
            .batch_execute(&format!("set search_path to {}", db.schema))
            .expect("schema");
        let mut keys: Vec<String> = client
            .query(
                "select key from spawn_alerts where kind = 'rewrite_refused'",
                &[],
            )
            .expect("alerts")
            .iter()
            .map(|row| row.get(0))
            .collect();
        keys.sort();
        let mut want = vec![
            format!("rewrite_refused:fork:{}:{work}", second.0),
            format!("rewrite_refused:set-aside:7:{work}"),
        ];
        want.sort();
        assert_eq!(keys, want);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Issue #7 through `merge_main` in pure D6: with an input in flight in
    /// the worker's session, main is not merged (the workspace and the branch
    /// stay as they were); with none, every merge is merged and recorded in
    /// PG/D6.
    #[test]
    fn merge_main_waits_for_a_busy_worker_and_records_every_merge() {
        use spawn_core::command::{CommandAction, Submission};
        use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
        use spawn_core::port::CommandQueue;
        let db = Db::new("merge_main");
        let (base, source, root, _mirror, store) = world(Some(&db), "merge-main");
        let (busy, busy_session) = db.task_on(&source, "busy");
        let (idle, idle_session) = db.task_on(&source, "idle");
        for agent in [&busy, &idle] {
            agent_with_work(&store, agent, |directory| {
                std::fs::write(directory.join("work.txt"), "mine\n").expect("write");
            });
        }
        // A person types into the busy worker: the input is in flight.
        db.store
            .submit(
                &Principal::new("human").expect("principal"),
                &Submission {
                    agent_id: AgentId::new(busy.clone()).expect("agent"),
                    session_id: SessionId::new(busy_session.clone()).expect("session"),
                    idempotency_key: IdempotencyKey::new("human-1").expect("key"),
                    action: CommandAction::Input {
                        text: "run the tests".to_string(),
                        tags: Vec::new(),
                    },
                },
            )
            .expect("submit");
        let busy_head = head(&store, &busy);
        for round in 0..3 {
            main_moves(Some(&db), &base, &store, |clone| {
                std::fs::write(clone.join(format!("main-{round}.txt")), "from main\n")
                    .expect("write");
            });
            let merge = super::merge_main(&db.store, &root, &busy, &busy_session);
            assert!(matches!(merge, Merge::Busy(_)), "{merge:?}");
            assert_eq!(head(&store, &busy), busy_head, "no merge while it is busy");
            assert!(!root.join(&busy).join(format!("main-{round}.txt")).exists());

            let merge = super::merge_main(&db.store, &root, &idle, &idle_session);
            let Merge::Merged { commit, .. } = &merge else {
                panic!("an idle worker gets main: {merge:?}");
            };
            assert_eq!(head(&store, &idle), *commit);
            assert_eq!(
                db.store
                    .latest_checkpoint(&idle)
                    .expect("checkpoint")
                    .as_deref(),
                Some(commit.as_str()),
                "recorded"
            );
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
