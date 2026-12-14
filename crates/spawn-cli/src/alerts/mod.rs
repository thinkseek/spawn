//! Alert monitor, conditions, notices, and CLI (`spawn alerts`, `spawn alert`).

mod archives;
mod budgets;
mod cli;
mod databases;
mod defects;
mod gates;
mod guardrails;
mod host;
mod host_fault_streaks;
mod integrator;
mod messages;
mod missions;
mod notices;
mod operations;
mod owner_requests;
mod parked;
mod postgres_log;
mod record;
mod scrub;
mod server_errors;
mod settings;
mod source_reds;
mod sources;
mod start;
mod state;
mod step;
mod stuck;
mod tasks;
mod time;
mod unverified;

pub(crate) use cli::{JUDGE_USAGE, USAGE, active_window, alert, command, window};
pub(crate) use scrub::scrub;
pub(crate) use settings::test_database_urls;
pub(crate) use state::{Event, Monitor};
pub(crate) use time::time_text;

// Named outside the alerts by tests only.
#[cfg(test)]
pub(crate) use host::{TMPFS_MAGIC, fs_type};
#[cfg(test)]
pub(crate) use settings::Settings;
#[cfg(test)]
pub(crate) use state::Dispatch;

#[cfg(test)]
mod tests;
