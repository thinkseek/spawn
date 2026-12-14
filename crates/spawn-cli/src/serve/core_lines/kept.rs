//! Kept groups: background-refreshed figure groups with age and staleness tracking.

use std::collections::BTreeMap;
use std::sync::Mutex;
#[cfg(test)]
use std::sync::{Arc, Condvar};
#[cfg(test)]
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Status {
    pub(crate) group: &'static str,
    pub(crate) as_of_ms: Option<i64>,
    pub(crate) first_tried_ms: Option<i64>,
    pub(crate) every_ms: i64,
    pub(crate) stale_ms: i64,
    pub(crate) last_error: Option<String>,
    pub(crate) refresh_ms: Option<u64>,
}

impl Status {
    pub(crate) fn age_ms(&self, now_ms: i64) -> Option<i64> {
        self.as_of_ms.map(|at| now_ms.saturating_sub(at).max(0))
    }

    pub(crate) fn stale_since_ms(&self) -> Option<i64> {
        self.as_of_ms
            .or(self.first_tried_ms)
            .map(|from| from.saturating_add(self.stale_ms))
    }

    pub(crate) fn stale(&self, now_ms: i64) -> bool {
        self.stale_since_ms().is_some_and(|since| now_ms >= since)
    }

    pub(crate) fn json(&self, now_ms: i64) -> Value {
        json!({
            "group": self.group,
            "as_of_ms": self.as_of_ms,
            "age_ms": self.age_ms(now_ms),
            "every_ms": self.every_ms,
            "stale_ms": self.stale_ms,
            "stale": self.stale(now_ms),
            "stale_since_ms": self.stale_since_ms(),
            "last_error": self.last_error,
            "refresh_ms": self.refresh_ms,
        })
    }
}

#[cfg(test)]
pub(crate) struct Served<T> {
    pub(crate) value: Option<Arc<T>>,
    pub(crate) as_of_ms: Option<i64>,
}

#[cfg(test)]
struct State<T> {
    kept: Option<(i64, Arc<T>)>,
    refreshing: bool,
    first_deadline: Option<Instant>,
    first_tried_ms: Option<i64>,
    last_error: Option<String>,
    refresh_ms: Option<u64>,
}

#[cfg(test)]
pub(crate) struct Group<T> {
    name: &'static str,
    every_ms: i64,
    stale_ms: i64,
    first_wait: Duration,
    state: Mutex<State<T>>,
    done: Condvar,
}

trait Report: Sync {
    fn status(&self) -> Status;
}

#[cfg(test)]
impl<T: Send + Sync + 'static> Report for Group<T> {
    fn status(&self) -> Status {
        Group::status(self)
    }
}

static GROUPS: Mutex<BTreeMap<&'static str, &'static dyn Report>> = Mutex::new(BTreeMap::new());

pub(crate) fn statuses() -> Vec<Status> {
    GROUPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .map(|group| group.status())
        .collect()
}

#[cfg(test)]
struct Refreshing<T: Send + Sync + 'static> {
    group: &'static Group<T>,
    begun: Instant,
    ended: bool,
}

#[cfg(test)]
impl<T: Send + Sync + 'static> Drop for Refreshing<T> {
    fn drop(&mut self) {
        let mut state = self.group.lock();
        state.refreshing = false;
        if !self.ended {
            let took = self.begun.elapsed();
            state.refresh_ms = Some(millis(took));
            state.last_error = Some("the refresh panicked".to_string());
            eprintln!(
                "core lines: {} refresh failed after {} ms: the refresh panicked",
                self.group.name,
                took.as_millis()
            );
        }
        drop(state);
        self.group.done.notify_all();
    }
}

#[cfg(test)]
fn millis(took: Duration) -> u64 {
    u64::try_from(took.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
impl<T: Send + Sync + 'static> Group<T> {
    pub(crate) const fn new(
        group: &'static str,
        every_ms: i64,
        stale_ms: i64,
        first_wait: Duration,
    ) -> Self {
        Self {
            name: group,
            every_ms,
            stale_ms,
            first_wait,
            state: Mutex::new(State {
                kept: None,
                refreshing: false,
                first_deadline: None,
                first_tried_ms: None,
                last_error: None,
                refresh_ms: None,
            }),
            done: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State<T>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn status(&self) -> Status {
        let state = self.lock();
        Status {
            group: self.name,
            as_of_ms: state.kept.as_ref().map(|(at, _)| *at),
            first_tried_ms: state.first_tried_ms,
            every_ms: self.every_ms,
            stale_ms: self.stale_ms,
            last_error: state.last_error.clone(),
            refresh_ms: state.refresh_ms,
        }
    }

    pub(crate) fn get(
        &'static self,
        now_ms: i64,
        refresh: impl FnOnce(i64) -> Result<(T, String), String> + Send + 'static,
    ) -> Served<T> {
        GROUPS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(self.name)
            .or_insert(self);
        let mut state = self.lock();
        let fresh = state
            .kept
            .as_ref()
            .is_some_and(|(at, _)| (0..self.every_ms).contains(&now_ms.saturating_sub(*at)));
        if !fresh && !state.refreshing {
            state.refreshing = true;
            state.first_tried_ms.get_or_insert(now_ms);
            state.first_deadline = state
                .kept
                .is_none()
                .then(|| Instant::now() + self.first_wait);
            let group: &'static Group<T> = self;
            std::thread::spawn(move || {
                let mut guard = Refreshing {
                    group,
                    begun: Instant::now(),
                    ended: false,
                };
                let read = refresh(now_ms);
                let took = guard.begun.elapsed();
                let mut state = group.lock();
                state.refresh_ms = Some(millis(took));
                match read {
                    Ok((value, said)) => {
                        state.kept = Some((now_ms, Arc::new(value)));
                        state.last_error = None;
                        eprintln!(
                            "core lines: {} refreshed in {} ms ({said})",
                            group.name,
                            took.as_millis()
                        );
                    }
                    Err(error) => {
                        eprintln!(
                            "core lines: {} refresh failed after {} ms: {error}",
                            group.name,
                            took.as_millis()
                        );
                        state.last_error = Some(error);
                    }
                }
                guard.ended = true;
                drop(state);
                drop(guard);
            });
        }
        if state.kept.is_none() && state.refreshing {
            let left = state.first_deadline.map_or(Duration::ZERO, |d| {
                d.saturating_duration_since(Instant::now())
            });
            state = self
                .done
                .wait_timeout_while(state, left, |s| s.kept.is_none() && s.refreshing)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        Served {
            value: state.kept.as_ref().map(|(_, v)| Arc::clone(v)),
            as_of_ms: state.kept.as_ref().map(|(at, _)| *at),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Group, Status, statuses};
    use std::time::Duration;

    #[test]
    fn kept_group_caches_refreshes_and_reports_statuses() {
        let g: &'static Group<u32> = Box::leak(Box::new(Group::new(
            "test-kept",
            60_000,
            900_000,
            Duration::from_secs(2),
        )));
        let s1 = g.get(1_000, |_| Ok((42, "ok".into())));
        assert_eq!(s1.value.as_deref(), Some(&42));
        assert_eq!(s1.as_of_ms, Some(1_000));
        let s2 = g.get(2_000, |_| Ok((99, "later".into())));
        assert_eq!(s2.value.as_deref(), Some(&42));
        let st = g.status();
        assert!(matches!(st, Status { .. }));
        let _ = statuses();
    }
}
