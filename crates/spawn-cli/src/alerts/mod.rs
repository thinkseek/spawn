//! Alert monitor, conditions, notices, and CLI (`spawn alerts`, `spawn alert`).

mod cli;
mod defects;
mod delivery_rules;
mod guardrails;
mod host;
mod integrator;
mod messages;
mod missions;
mod notices;
mod operations;
mod record;
pub(crate) mod self_heal;
mod server_errors;
mod settings;
mod sources;
mod start;
mod state;
mod step;
mod storage_rules;
mod tasks;
mod util;

pub(crate) use cli::{JUDGE_USAGE, USAGE, active_window, alert, command, window};
pub(crate) use operations::graft_monitor_dir;
pub(crate) use settings::test_database_urls;
pub(crate) use state::{Event, Monitor};
pub(crate) use util::{scrub, time_text};

// Named outside the alerts by tests only.
#[cfg(test)]
pub(crate) use host::{TMPFS_MAGIC, fs_type};
#[cfg(test)]
pub(crate) use operations::{desired_graft_monitor_alerts, sync_graft_monitor_alerts_in};
#[cfg(test)]
pub(crate) use settings::Settings;

#[cfg(test)]
mod tests;
