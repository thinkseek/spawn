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
pub(crate) use operations::{
    extract_graft_evidence_fields, graft_monitor_dir, graft_reason_reports_unhealthy_peers,
    open_graft_host_peers_alert,
};
pub(crate) use settings::test_database_urls;
pub(crate) use state::{Event, Monitor};
pub(crate) use util::{parse_span, scrub, time_text};

// Named outside the alerts by tests only.
#[cfg(test)]
pub(crate) use host::{TMPFS_MAGIC, fs_type};
#[cfg(test)]
pub(crate) use operations::{
    desired_graft_monitor_alert_entries, desired_graft_monitor_alerts,
    graft_host_row_reports_unhealthy_peers, graft_patrol_row_reports_unhealthy_peers,
    sync_graft_monitor_alerts_in,
};
#[cfg(test)]
pub(crate) use settings::Settings;

#[cfg(test)]
mod tests;
