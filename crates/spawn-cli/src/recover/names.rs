//! Wire names of the interruption causes and the recovery paths, and each
//! cause's default way back.

use super::{Cause, Path};

/// Wire names and default recovery paths for [`Cause`]
/// (`spawn_host_record`'s interruption cause vocabulary).
pub(crate) trait CauseExt {
    fn name(self) -> &'static str;
    fn path(self) -> Path;
}

impl CauseExt for Cause {
    fn name(self) -> &'static str {
        match self {
            Self::Exited => "exited",
            Self::Crashed => "crashed",
            Self::MemoryLimit => "memory_limit",
            Self::ContextExhausted => "context_exhausted",
            Self::ModelUnavailable => "model_unavailable",
            Self::ModelAuth => "model_auth",
            Self::ModelError => "model_error",
            Self::HostRestart => "host_restart",
            Self::DatabaseUnavailable => "database_unavailable",
            Self::DiskFull => "disk_full",
            Self::Budget => "budget",
            Self::Stopped => "stopped",
            Self::Restarted => "restarted",
            Self::Reassigned => "reassigned",
        }
    }

    /// The way back this cause takes.
    fn path(self) -> Path {
        match self {
            Self::Exited | Self::Crashed | Self::MemoryLimit | Self::HostRestart => Path::Resume,
            Self::ContextExhausted | Self::Budget => Path::Handoff,
            Self::ModelUnavailable
            | Self::ModelAuth
            | Self::DatabaseUnavailable
            | Self::DiskFull => Path::Wait,
            Self::ModelError | Self::Stopped | Self::Restarted | Self::Reassigned => Path::Final,
        }
    }
}

/// Wire names for [`Path`] (`spawn_host_record`'s recovery path vocabulary).
pub(crate) trait PathExt {
    fn name(self) -> &'static str;
}

impl PathExt for Path {
    fn name(self) -> &'static str {
        match self {
            Self::Resume => "resume",
            Self::Handoff => "handoff",
            Self::Wait => "wait",
            Self::Final => "final",
        }
    }
}
