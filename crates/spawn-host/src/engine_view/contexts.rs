//! The per-launch contexts the planning steps share, and each engine's
//! off-home data plan.

use std::path::{Path, PathBuf};

use super::engines::AgyWorkerHome;

pub(super) struct PlannedBinds<'a> {
    pub(super) home: &'a Path,
    pub(super) workspace_src: &'a Path,
    pub(super) workspace_dest: &'a Path,
    pub(super) engine_home: &'a Path,
    pub(super) tmpdir: &'a Path,
    pub(super) worker_runtime: &'a Path,
    pub(super) data_plan: Option<&'a EngineDataPlan>,
    pub(super) mask_claude_cc_socks: bool,
    pub(super) mask_gemini_agy: bool,
    pub(super) extra_binds: &'a [(PathBuf, bool)],
    pub(super) engine_ro_binaries: &'a [(PathBuf, PathBuf)],
    pub(super) host_inherit_binds: &'a [(PathBuf, PathBuf)],
}

pub(super) struct BindContext<'a> {
    pub(super) workspace_src: &'a Path,
    pub(super) workspace_dest: &'a Path,
    pub(super) private: &'a Path,
    pub(super) masked: &'a [&'a PathBuf],
}

pub(super) struct InheritCheckCtx<'a> {
    pub(super) bind: &'a BindContext<'a>,
    pub(super) home: &'a Path,
    pub(super) engine_home: &'a Path,
    pub(super) forbidden: &'a [PathBuf],
    pub(super) engine_homes: &'a [PathBuf],
}

pub(super) struct AgyDataPlan {
    pub(super) home: AgyWorkerHome,
    pub(super) worker_home: PathBuf,
    pub(super) worker_tmp: PathBuf,
    pub(super) overlays: Vec<(PathBuf, &'static str)>,
    pub(super) shared_brain: Option<PathBuf>,
}

pub(super) struct ClaudeDataPlan {
    pub(super) worker_home: PathBuf,
    pub(super) worker_tmp: PathBuf,
    pub(super) host_projects: PathBuf,
    pub(super) claude_json: PathBuf,
    pub(super) ro_overlays: Vec<(PathBuf, &'static str, bool)>,
}

pub(super) struct CodexDataPlan {
    pub(super) worker_home: PathBuf,
    pub(super) worker_tmp: PathBuf,
    pub(super) host_sessions: PathBuf,
    pub(super) ro_overlays: Vec<(PathBuf, &'static str, bool)>,
}

pub(super) struct GeminiDataPlan {
    pub(super) worker_home: PathBuf,
    pub(super) worker_tmp: PathBuf,
    pub(super) host_sessions: PathBuf,
    pub(super) ro_overlays: Vec<(PathBuf, &'static str, bool)>,
}

pub(super) enum EngineDataPlan {
    Agy(AgyDataPlan),
    Claude(ClaudeDataPlan),
    Codex(CodexDataPlan),
    Gemini(GeminiDataPlan),
}

impl EngineDataPlan {
    pub(super) fn worker_tmp(&self) -> Option<&Path> {
        match self {
            Self::Agy(plan) => {
                (plan.home == AgyWorkerHome::PerWorker).then_some(plan.worker_tmp.as_path())
            }
            Self::Claude(plan) => Some(plan.worker_tmp.as_path()),
            Self::Codex(plan) => Some(plan.worker_tmp.as_path()),
            Self::Gemini(plan) => Some(plan.worker_tmp.as_path()),
        }
    }
}
