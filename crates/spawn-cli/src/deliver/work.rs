//! Everything delivery decides from besides the per-session facts
//! ([`Work`]), how it is read from the store, and whose turn it is.

use std::collections::BTreeSet;

use spawn_core::mission::TaskState;
use spawn_postgres::PostgresStore;

use super::cancel::Cancelled;
use super::engines::Engines;
use super::news::News;
use super::pause::PausedMission;
use super::rows::{Moved, Resident, TaskRow};
use super::waits::Waits;

/// Everything delivery decides from, besides the per-session facts.
#[derive(Debug, Clone, Default)]
pub(crate) struct Work {
    pub(crate) tasks: Vec<TaskRow>,
    pub(crate) news: News,
    /// Retired residents, as (agent, session).
    pub(crate) retired: Vec<(String, String)>,
    /// Every resident, by name (objective 239: work stealing's pools).
    pub(crate) residents: Vec<Resident>,
    /// Residents whose latest delivered task is cancelled.
    pub(crate) cancelled: Vec<Cancelled>,
    /// The latest `source.moved` record, if any.
    pub(crate) moved: Option<Moved>,
    /// The owner's pauses and unpauses ([`PausedMission`]).
    pub(crate) pauses: Vec<PausedMission>,
    /// The delivery waits (the defaults, unless the loop set its settings).
    pub(crate) waits: Waits,
    /// The engines this host can start, as its capability probe found them
    /// (none probed yet, unless the loop set them).
    pub(crate) engines: Engines,
}

enum LoadFailure {
    Rejected(String),
    Fatal(String),
}

impl LoadFailure {
    fn into_message(self) -> String {
        match self {
            Self::Rejected(message) | Self::Fatal(message) => message,
        }
    }
}

fn decode_field<T: serde::de::DeserializeOwned>(
    bundle: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    what: &str,
) -> Result<T, LoadFailure> {
    let value = bundle
        .remove(key)
        .ok_or_else(|| LoadFailure::Fatal(format!("{what}: missing `{key}` in work bundle")))?;
    serde_json::from_value(value).map_err(|error| LoadFailure::Fatal(format!("{what}: {error}")))
}

/// Refuses a row its query never yields, so no reading of one is a
/// guess: a task's [`Predecessor`](super::rows::Predecessor) fields that do not read as one
/// ([`TaskRow::predecessor`]), and a reassign named by half
/// (`reassigned_as` and `reassigned_to_session` are one row's id and
/// session, `DELIVERY_TASKS` and `CANCELLED_DELIVERIES` alike).
pub(super) fn check_rows(tasks: &[TaskRow], cancelled: &[Cancelled]) -> Result<(), String> {
    let reassigned = |what: &str, id: i64, task: Option<i64>, session: Option<&str>| {
        if task.is_some() == session.is_some() {
            Ok(())
        } else {
            Err(format!(
                "{what}: task {id}: `reassigned_as` and `reassigned_to_session` name one \
                 reassign, both or neither"
            ))
        }
    };
    for task in tasks {
        task.predecessor()
            .map_err(|error| format!("delivery rows: {error}"))?;
        reassigned(
            "delivery rows",
            task.id,
            task.reassigned_as,
            task.reassigned_to_session.as_deref(),
        )?;
    }
    for row in cancelled {
        reassigned(
            "cancelled deliveries",
            row.id,
            row.reassigned_as,
            row.reassigned_to_session.as_deref(),
        )?;
    }
    Ok(())
}

impl Work {
    /// Read the mission layer's rows.
    pub(crate) fn load(store: &PostgresStore) -> Result<Self, String> {
        Self::load_with_access(store).map_err(LoadFailure::into_message)
    }

    /// Read the mission layer's rows when the caller's database login is
    /// permitted to read the dispatcher tables, returning `Ok(None)` on SQL
    /// privilege refusal so restricted logins (such as `spawn_supervisor`) can
    /// degrade cleanly.
    pub(crate) fn load_if_permitted(store: &PostgresStore) -> Result<Option<Self>, String> {
        match Self::load_with_access(store) {
            Ok(work) => Ok(Some(work)),
            Err(LoadFailure::Rejected(_)) => Ok(None),
            Err(LoadFailure::Fatal(error)) => Err(error),
        }
    }

    fn load_with_access(store: &PostgresStore) -> Result<Self, LoadFailure> {
        let raw = store.work_bundle().map_err(|error| match error {
            spawn_core::port::StoreError::Rejected(_) => LoadFailure::Rejected(error.to_string()),
            other => LoadFailure::Fatal(other.to_string()),
        })?;
        let serde_json::Value::Object(mut bundle) = raw else {
            return Err(LoadFailure::Fatal(
                "work bundle: expected JSON object".into(),
            ));
        };
        // The roster, read once: the retired residents and the pools.
        let residents: Vec<Resident> = decode_field(&mut bundle, "residents", "resident roster")?;
        let retired = residents
            .iter()
            .filter(|resident| resident.state == "retired")
            .map(|resident| (resident.agent_id.clone(), resident.session_id.clone()))
            .collect();
        let tasks: Vec<TaskRow> = decode_field(&mut bundle, "tasks", "delivery rows")?;
        let cancelled: Vec<Cancelled> =
            decode_field(&mut bundle, "cancelled", "cancelled deliveries")?;
        check_rows(&tasks, &cancelled).map_err(LoadFailure::Fatal)?;
        Ok(Self {
            tasks,
            news: decode_field(&mut bundle, "news", "mission news")?,
            retired,
            residents,
            cancelled,
            moved: decode_field(&mut bundle, "moved", "latest source.moved")?,
            pauses: decode_field(&mut bundle, "pauses", "mission pauses")?,
            waits: Waits::default(),
            engines: Engines::default(),
        })
    }

    /// Whether the owner has paused `mission` (objective 099).
    pub(crate) fn paused(&self, mission: i64) -> bool {
        self.pauses
            .iter()
            .any(|pause| pause.id == mission && pause.pause_event.is_some())
    }

    /// Sessions whose tasks are in one of `states`.
    pub(super) fn sessions_in(&self, states: &[TaskState]) -> BTreeSet<&str> {
        self.tasks
            .iter()
            .filter(|task| states.contains(&task.state))
            .map(|task| task.session_id.as_str())
            .collect()
    }

    /// Sessions whose open task (delivered, under review, waiting for the
    /// gate, or landing) keeps the next one waiting: a revision continues in
    /// the same context, and no other task is mixed in before it closes.
    pub(crate) fn blocked(&self) -> BTreeSet<&str> {
        let mut blocked = self.sessions_in(&[
            TaskState::Delivered,
            TaskState::Reported,
            TaskState::Landing,
        ]);
        blocked.extend(
            self.tasks
                .iter()
                .filter(|task| task.state == TaskState::Accepted && task.gated)
                .map(|task| task.session_id.as_str()),
        );
        // A resident not yet told that its latest task was cancelled gets
        // nothing else first.
        blocked.extend(
            self.cancelled
                .iter()
                .filter(|cancelled| !cancelled.told)
                .map(|cancelled| cancelled.session_id.as_str()),
        );
        blocked
    }

    /// Sessions with a task being worked on here right now: a task
    /// delivered to a node (AR-5C) is worked on there, never by its
    /// session here.
    pub(crate) fn in_flight(&self) -> BTreeSet<&str> {
        self.tasks
            .iter()
            .filter(|task| task.state == TaskState::Delivered && !task.is_a_nodes_work())
            .map(|task| task.session_id.as_str())
            .collect()
    }

    /// Whether `session` holds a task delivered to a node (AR-5C): its
    /// session here runs none of it, so it is neither stopped nor resumed
    /// for it here.
    pub(crate) fn serves_a_node(&self, session: &str) -> bool {
        self.tasks.iter().any(|task| {
            task.session_id == session
                && task.state == TaskState::Delivered
                && task.is_a_nodes_work()
        })
    }

    /// Sessions the mission layer manages (they have recent tasks, or are
    /// residents).
    pub(crate) fn managed(&self, session: &str) -> bool {
        session.starts_with("session_resident_")
            || self.tasks.iter().any(|task| task.session_id == session)
    }
}

/// Collapse whitespace so formatting differences do not bypass in-flight
/// duplicate brief detection (#63).
fn normalize_brief(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// If a waiting task in `Assigned` state duplicates the normalized brief of
/// another already `Delivered` task in the same mission, return that earlier
/// in-flight task so delivery is held rather than dispatched blindly (#63).
/// Explicit reassignments (`reassign_of`), reissues (`reissue_of`), and
/// revisions (`Revise`) are never held here, nor is a contracted task: its
/// leases are its dedup (`spawn_task_contract` refuses an exclusive
/// overlap with another open task, 23P01), and two contracts with one
/// brief and disjoint leases are parallel work, not a duplicate. A
/// brief-only task keeps the brief equality.
pub(crate) fn duplicate_in_flight<'a>(work: &'a Work, task: &TaskRow) -> Option<&'a TaskRow> {
    if task.state != TaskState::Assigned
        || task.is_revision()
        || task.contract.is_some()
        || !matches!(task.predecessor(), Ok(None))
    {
        return None;
    }
    let wanted = normalize_brief(&task.brief);
    if wanted.is_empty() {
        return None;
    }
    work.tasks.iter().find(|other| {
        other.id != task.id
            && other.mission_id == task.mission_id
            && other.state == TaskState::Delivered
            && other.reassigned_as != Some(task.id)
            && normalize_brief(&other.brief) == wanted
    })
}
