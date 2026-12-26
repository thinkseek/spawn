//! Background-cached unowned scratch and leaked test schemas readings.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::schemas::{self, UrlFile};
use super::scratch::{self, Bound, Claimed, Unowned};
use crate::serve::lock::lock;

pub(super) const READ_EVERY_MS: i64 = 600_000;
pub(super) const FIRST_WAIT: Duration = Duration::from_secs(10);
const LISTED: usize = 20;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Settings {
    pub(super) roots: Vec<PathBuf>,
    pub(super) excludes: Vec<PathBuf>,
    pub(super) bound: Bound,
    pub(super) url_files: Vec<UrlFile>,
}

fn bound(section: &Value) -> Bound {
    let whole = |field: &str| section[field].as_u64().filter(|v| *v >= 1);
    match (whole("entries"), whole("ms")) {
        (Some(entries), Some(ms)) => Bound {
            entries,
            time: Duration::from_millis(ms),
        },
        _ => Bound::DEFAULT,
    }
}

pub(super) fn settings(text: Option<&str>) -> Settings {
    let Some(value) = text.and_then(|t| serde_json::from_str::<Value>(t).ok()) else {
        return Settings::default();
    };
    let section = &value["storage"];
    let paths = |field: &str| -> Vec<PathBuf> {
        section[field]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .collect()
    };
    let url_files = section["test_database_url_files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some(UrlFile {
                name: entry["name"].as_str()?.to_string(),
                path: PathBuf::from(entry["url_file"].as_str()?),
            })
        })
        .collect();
    Settings {
        roots: paths("scratch_roots"),
        excludes: paths("scratch_exclude"),
        bound: bound(&section["scratch_bound"]),
        url_files,
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Plan {
    pub(super) roots: Vec<PathBuf>,
    pub(super) excludes: Vec<PathBuf>,
    pub(super) bound: Bound,
    pub(super) never: Vec<PathBuf>,
    pub(super) servers: Vec<(String, String)>,
    pub(super) seen: Option<PathBuf>,
}

impl std::fmt::Debug for Plan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Plan")
            .field("roots", &self.roots)
            .field("excludes", &self.excludes)
            .field("bound", &self.bound)
            .field(
                "servers",
                &self.servers.iter().map(|(n, _)| n).collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

pub(super) fn plan(settings: &Settings) -> (Plan, Vec<(String, String)>) {
    let live = crate::env_value("SPAWN_DATABASE_URL");
    let uid = spawn_host::process::current_uid();
    let mut servers: Vec<(String, String)> = crate::alerts::test_database_urls()
        .into_iter()
        .map(|(role, url)| (role.to_string(), url.0))
        .collect();
    let defaults = crate::config::libpq_defaults();
    let mut refused = Vec::new();
    for file in &settings.url_files {
        match schemas::url_from_file_with(&file.path, live.as_deref(), uid, &defaults) {
            Ok(url) => servers.push((file.name.clone(), url)),
            Err(why) => refused.push((file.name.clone(), why)),
        }
    }
    let plan = Plan {
        roots: settings.roots.clone(),
        excludes: settings.excludes.clone(),
        bound: settings.bound,
        never: scratch::never_counted(&crate::storage::projects_path()),
        servers,
        seen: crate::env_value("SPAWN_WORKSPACE_ROOT")
            .map(|root| PathBuf::from(root).join(schemas::SEEN_FILE)),
    };
    (plan, refused)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Server {
    pub(super) name: String,
    pub(super) schemas: u64,
    pub(super) leaked: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Reading {
    pub(super) unowned: Option<Vec<Unowned>>,
    pub(super) claimed: Vec<Claimed>,
    pub(super) servers: Vec<Server>,
    pub(super) refused: Vec<(PathBuf, String)>,
}

impl Reading {
    pub(super) fn unowned_bytes(&self) -> Value {
        if !self.refused.is_empty() {
            return Value::Null;
        }
        self.unowned.as_ref().map_or(Value::Null, |entries| {
            json!(entries.iter().map(|e| e.bytes).sum::<u64>())
        })
    }

    pub(super) fn leaked(&self) -> Value {
        if self.servers.is_empty() {
            Value::Null
        } else {
            json!(self.servers.iter().map(|s| s.leaked).sum::<u64>())
        }
    }
}

static SEEN: Mutex<BTreeMap<String, i64>> = Mutex::new(BTreeMap::new());

pub(super) fn read(plan: &Plan, previous: Option<&Reading>, now_ms: i64, bound: Bound) -> Reading {
    let (unowned, claimed) = if plan.roots.is_empty() {
        (None, Vec::new())
    } else {
        match scratch::walk(
            &plan.roots,
            &plan.excludes,
            &plan.never,
            now_ms,
            &crate::integrate::still_runs,
            bound,
        ) {
            Ok(walk) => (Some(walk.unowned), walk.claimed),
            Err(why) => {
                eprintln!("core-lines: scratch nobody owns: {why}; the previous figure is kept");
                previous.map_or((None, Vec::new()), |prev| {
                    (prev.unowned.clone(), still_there(&prev.claimed))
                })
            }
        }
    };
    let mut seen = match &plan.seen {
        Some(path) => schemas::read_seen(path),
        None => lock(&SEEN).clone(),
    };
    let mut changed = false;
    let mut servers = Vec::new();
    let passfile = crate::config::pg_passfile();
    for (name, url) in &plan.servers {
        let listed = match spawn_postgres::test_schemas_with_passfile(url, passfile.as_deref()) {
            Ok(listed) => listed,
            Err(error) => {
                eprintln!("core-lines: the test server {name} is left out: {error}");
                continue;
            }
        };
        let rows = listed.as_array().cloned().unwrap_or_default();
        let names: Vec<&str> = rows.iter().filter_map(|r| r["name"].as_str()).collect();
        changed |= schemas::update_seen(&mut seen, name, &names, now_ms);
        servers.push(Server {
            name: name.clone(),
            schemas: u64::try_from(rows.len()).unwrap_or(u64::MAX),
            leaked: schemas::leaked(&rows, name, &seen, now_ms, &schemas::pid_runs),
        });
    }
    if changed {
        match &plan.seen {
            Some(path) => {
                if let Err(why) = schemas::write_seen(path, &seen) {
                    eprintln!("core-lines: the test schemas' first sights: {why}");
                }
            }
            None => *lock(&SEEN) = seen,
        }
    }
    Reading {
        unowned,
        claimed,
        servers,
        refused: scratch::refused_roots(&plan.roots, &plan.excludes),
    }
}

fn still_there(claimed: &[Claimed]) -> Vec<Claimed> {
    claimed
        .iter()
        .filter(|folder| {
            std::fs::symlink_metadata(&folder.path).is_ok_and(|m| m.file_type().is_dir())
        })
        .cloned()
        .collect()
}

pub(super) fn claimed_pairs(reading: Option<&Reading>) -> Vec<(i64, i64)> {
    let mut pairs: Vec<(i64, i64)> = Vec::new();
    for claimed in reading.map(|r| r.claimed.as_slice()).unwrap_or_default() {
        if let Some(pair) = claimed.claim.pair()
            && !pairs.contains(&pair)
        {
            pairs.push(pair);
        }
    }
    pairs
}

pub(super) fn scratch_json(
    plan: &Plan,
    reading: Option<&Reading>,
    landed: Option<&[(i64, i64)]>,
) -> Value {
    let claimed: Vec<Value> = reading
        .map(|r| r.claimed.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|folder| {
            let landed = match (landed, folder.claim.pair()) {
                (Some(landed), Some(pair)) => json!(landed.contains(&pair)),
                _ => Value::Null,
            };
            json!({
                "path": folder.path.display().to_string(),
                "agent": folder.claim.agent,
                "objective": folder.claim.objective,
                "created_ms": folder.claim.created_ms,
                "lease_until_ms": folder.claim.lease_until_ms,
                "bytes": folder.bytes,
                "build_bytes": folder.build_bytes,
                "landed": landed,
            })
        })
        .collect();
    let unowned: Vec<Value> = reading
        .and_then(|r| r.unowned.as_ref())
        .into_iter()
        .flatten()
        .take(LISTED)
        .map(|entry| {
            json!({
                "path": entry.path.display().to_string(),
                "bytes": entry.bytes,
                "reason": entry.reason.word(),
            })
        })
        .collect();
    let refused: Vec<Value> = reading
        .map(|r| r.refused.as_slice())
        .unwrap_or_default()
        .iter()
        .map(|(root, why)| json!({"root": root.display().to_string(), "why": why}))
        .collect();
    json!({
        "roots": plan.roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>(),
        "unowned": unowned,
        "refused": refused,
        "claimed": claimed,
    })
}

struct Owned {
    pair: (i64, i64),
    bytes: u64,
    folders: u64,
    leased: u64,
}

pub(super) fn landed_scratch(reading: Option<&Reading>, landed: Option<&[(i64, i64)]>) -> Value {
    let unmeasured = |note: &str| json!({"bytes": null, "by_owner": null, "note": note});
    let Some(reading) = reading else {
        return unmeasured("no scratch reading yet");
    };
    if !reading.refused.is_empty() {
        return unmeasured("a scratch root is refused (scratch.refused says why)");
    }
    if reading.unowned.is_none() {
        return unmeasured(
            "no complete scratch walk yet (no scratch roots, or none within storage.scratch_bound)",
        );
    }
    let Some(landed) = landed else {
        return unmeasured("the claimed folders' landings could not be read");
    };
    let mut rows: BTreeMap<(String, String), Owned> = BTreeMap::new();
    for folder in &reading.claimed {
        let Some(pair) = folder.claim.pair().filter(|p| landed.contains(p)) else {
            continue;
        };
        let row = rows
            .entry((folder.claim.agent.clone(), folder.claim.objective.clone()))
            .or_insert(Owned {
                pair,
                bytes: 0,
                folders: 0,
                leased: 0,
            });
        row.bytes = row
            .bytes
            .saturating_add(folder.bytes.unwrap_or(folder.build_bytes));
        row.folders += 1;
        if folder.bytes.is_none() {
            row.leased += 1;
        }
    }
    let mut rows: Vec<((String, String), Owned)> = rows.into_iter().collect();
    rows.sort_by(|((aa, oa), a), ((ab, ob), b)| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| aa.cmp(ab))
            .then_with(|| a.pair.cmp(&b.pair))
            .then_with(|| oa.cmp(ob))
    });
    let total = rows
        .iter()
        .fold(0_u64, |sum, (_, row)| sum.saturating_add(row.bytes));
    let by_owner: Vec<Value> = rows
        .into_iter()
        .map(|((agent, objective), row)| {
            json!({
                "agent": agent, "objective": objective, "bytes": row.bytes,
                "folders": row.folders, "leased": row.leased,
            })
        })
        .collect();
    json!({"bytes": total, "by_owner": by_owner, "note": null})
}

pub(super) fn test_schemas_json(reading: Option<&Reading>) -> Value {
    json!(
        reading
            .map(|r| r.servers.as_slice())
            .unwrap_or_default()
            .iter()
            .map(|s| json!({ "server": s.name, "schemas": s.schemas, "leaked": s.leaked }))
            .collect::<Vec<_>>()
    )
}

struct Kept {
    at_ms: i64,
    plan: Plan,
    reading: Arc<Reading>,
}

#[derive(Default)]
struct State {
    kept: Option<Kept>,
    refreshing: bool,
    first_deadline: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Cache {
    state: Mutex<State>,
    done: Condvar,
}

struct Refreshing(Arc<Cache>);

impl Drop for Refreshing {
    fn drop(&mut self) {
        lock(&self.0.state).refreshing = false;
        self.0.done.notify_all();
    }
}

impl Cache {
    pub(super) fn get(
        self: &Arc<Self>,
        plan: &Plan,
        now_ms: i64,
        first_wait: Duration,
        read: impl FnOnce(&Plan, Option<&Reading>, i64) -> Reading + Send + 'static,
    ) -> Option<Arc<Reading>> {
        let mut state = lock(&self.state);
        if let Some(kept) = state.kept.as_ref().filter(|kept| {
            kept.plan == *plan && (0..READ_EVERY_MS).contains(&now_ms.saturating_sub(kept.at_ms))
        }) {
            return Some(Arc::clone(&kept.reading));
        }
        if !state.refreshing {
            state.refreshing = true;
            state.first_deadline = state.kept.is_none().then(|| Instant::now() + first_wait);
            let cache = Arc::clone(self);
            let previous = state.kept.as_ref().map(|k| Arc::clone(&k.reading));
            let plan = plan.clone();
            std::thread::spawn(move || {
                let guard = Refreshing(Arc::clone(&cache));
                let reading = Arc::new(read(&plan, previous.as_deref(), now_ms));
                lock(&cache.state).kept = Some(Kept {
                    at_ms: now_ms,
                    plan,
                    reading,
                });
                drop(guard);
            });
        }
        if let Some(kept) = &state.kept {
            return Some(Arc::clone(&kept.reading));
        }
        let left = state.first_deadline.map_or(Duration::ZERO, |d| {
            d.saturating_duration_since(Instant::now())
        });
        let (state, _) = self
            .done
            .wait_timeout_while(state, left, |s| s.kept.is_none() && s.refreshing)
            .unwrap_or_else(PoisonError::into_inner);
        state.kept.as_ref().map(|k| Arc::clone(&k.reading))
    }
}

static CACHE: LazyLock<Arc<Cache>> = LazyLock::new(|| Arc::new(Cache::default()));

pub(super) struct Now {
    pub(super) plan: Plan,
    pub(super) reading: Option<Arc<Reading>>,
    pub(super) refused: Vec<(String, String)>,
}

pub(super) fn now(text: Option<&str>, now_ms: i64) -> Now {
    let (plan, refused) = plan(&settings(text));
    let reading = if plan.roots.is_empty() && plan.servers.is_empty() {
        Some(Arc::new(Reading::default()))
    } else {
        CACHE.get(&plan, now_ms, FIRST_WAIT, |plan, previous, now_ms| {
            read(plan, previous, now_ms, plan.bound)
        })
    };
    Now {
        plan,
        reading,
        refused,
    }
}

#[cfg(test)]
mod tests {
    use super::{Plan, read};
    use crate::serve::core_lines::scratch::Bound;

    #[test]
    fn unowned_read_empty_plan_returns_none() {
        let r = read(&Plan::default(), None, 1_000, Bound::default());
        assert!(r.unowned.is_none());
    }
}
