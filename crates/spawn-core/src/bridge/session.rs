//! A start's refusals: refused, main merged, the transcript it resumes and

use super::input_rules::files_digest;
use super::report::TickReport;
use super::state::Bridge;
use super::steps_state::mount_released_key;
use crate::command::{Claimed, Outcome};
use crate::driver::AgentDriver;
use crate::event::{ArtifactRef, CheckpointReason, CommandStep, EventKind, Source};
use crate::id::{AgentId, BranchName, WorkspaceId};
use crate::port::{BaseMerge, StoreError};

impl Bridge {
    pub(super) fn refused_start(
        &mut self,
        claimed: &Claimed,
        workspace: &WorkspaceId,
        why: String,
    ) -> Result<Outcome, StoreError> {
        self.catch_up()?;
        let theirs = self
            .running(&claimed.session_id)
            .is_some_and(|active| active.workspace == *workspace);
        if theirs {
            return Ok(Outcome::Failed(why));
        }
        Ok(self.give_up_mount(claimed, workspace, why))
    }

    pub(super) fn merge_main_at_start(
        &self,
        claimed: &Claimed,
        branch: &BranchName,
        report: &mut TickReport,
    ) -> Result<(), StoreError> {
        let session = &claimed.session_id;
        match self.workspaces.merge_main_clean(branch) {
            Ok(BaseMerge::Current) => Ok(()),
            Ok(BaseMerge::Merged { commit, files }) => {
                let artifact = ArtifactRef {
                    project: self.workspaces.project().to_string(),
                    branch: branch.clone(),
                    commit,
                };
                self.record_commit(
                    &claimed.agent_id,
                    session,
                    None,
                    Source::Bridge,
                    Some(format!("commit:{}", artifact.commit)),
                    EventKind::ArtifactCommitted {
                        reason: CheckpointReason::BaseMerged,
                        artifact,
                        files,
                    },
                )
            }
            Ok(BaseMerge::Conflicted { files, .. }) => {
                report.warnings.push(format!(
                    "{session}: main conflicts with {branch} in {}; the execution starts on \
                     the branch as it is",
                    files.join(", ")
                ));
                let head = self
                    .workspaces
                    .branch_head(branch)
                    .ok()
                    .flatten()
                    .map_or_else(|| "-".to_string(), |head| head.to_string());
                self.append(
                    &claimed.agent_id,
                    session,
                    None,
                    Source::Bridge,
                    Some(format!("conflict:{head}:{:016x}", files_digest(&files))),
                    EventKind::MergeConflicted {
                        files,
                        marked: false,
                    },
                )
            }
            Err(error) => {
                report.warnings.push(format!(
                    "{session}: merge main into {branch}: {error}; the execution starts on the \
                     branch as it is"
                ));
                Ok(())
            }
        }
    }

    pub(super) fn resumed_transcript(
        &self,
        claimed: &Claimed,
        (driver, workspace): (&dyn AgentDriver, &WorkspaceId),
        native: &str,
        report: &mut TickReport,
    ) -> Result<Option<u64>, String> {
        self.ready_transcript(claimed, (driver, workspace), native, report)?;
        self.transcript_length(driver, workspace, &claimed.agent_id, native)
    }

    fn transcript_length(
        &self,
        driver: &dyn AgentDriver,
        workspace: &WorkspaceId,
        agent_id: &AgentId,
        native: &str,
    ) -> Result<Option<u64>, String> {
        let path = self.transcript_of(driver, workspace, Some(agent_id.as_str()), native);
        self.terminals
            .file_length(workspace, &path)
            .map_err(|error| format!("read {path}: {error}"))
    }

    pub(super) fn give_up_mount(
        &self,
        claimed: &Claimed,
        workspace: &WorkspaceId,
        why: String,
    ) -> Outcome {
        if let Err(error) = self.workspaces.unmount(workspace) {
            return Outcome::Failed(format!("{why}; unmount {workspace}: {error}"));
        }
        let generation = self.recorded_steps(claimed).mounts.max(1);
        match self.append(
            &claimed.agent_id,
            &claimed.session_id,
            None,
            Source::Bridge,
            Some(mount_released_key(claimed.command_id, generation)),
            EventKind::CommandStepped {
                command_id: claimed.command_id,
                step: CommandStep::MountReleased,
                workspace: Some(workspace.clone()),
            },
        ) {
            Ok(()) => Outcome::Failed(why),
            Err(error) => Outcome::Failed(format!("{why}; record the unmount: {error}")),
        }
    }
}
