//! Universal file provenance (PV1): which change made each file as it is,

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use postgres::Row;
use serde_json::{Map, Value, json};
use spawn_core::port::StoreError;

use crate::PostgresStore;

macro_rules! text_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $($(#[$vmeta])* $variant),+
        }

        impl $name {
            /// Every value, in the schema's order.
            pub const ALL: &'static [Self] = &[$(Self::$variant),+];

            /// The value as stored.
            #[must_use]
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),+
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = StoreError;

            fn from_str(text: &str) -> Result<Self, StoreError> {
                match text {
                    $($text => Ok(Self::$variant),)+
                    other => Err(StoreError::Backend(format!(
                        concat!("an unknown ", stringify!($name), ": {:?}"),
                        other
                    ))),
                }
            }
        }
    };
}

text_enum! {
    /// What a change did (`prov_changes.kind`).
    ProvChangeKind {
        /// An agent's edit of files.
        Edit => "edit",
        /// Content derived from other content (a build, a generator).
        Derive => "derive",
        /// A landing onto a source's main line.
        Land => "land",
        /// The undoing of an earlier change.
        Revert => "revert",
        /// Content brought in from outside.
        Import => "import",
    }
}

text_enum! {
    /// Who attributed a change (`prov_changes.attributed`).
    ProvAttributionSource {
        /// The host saw the change made.
        Host => "host",
        /// Attributed after the fact, by inference.
        Inferred => "inferred",
        /// Taken from an imported record.
        Imported => "imported",
    }
}

text_enum! {
    /// The point at which a change was recorded (`prov_changes.boundary`).
    ProvBoundary {
        /// A worker's checkpoint.
        Checkpoint => "checkpoint",
        /// A worker's submission.
        Submit => "submit",
        /// A landing.
        Land => "land",
        /// A job's end.
        Job => "job",
        /// A backfill of history.
        Backfill => "backfill",
    }
}

text_enum! {
    /// What kind of content an entry is (`prov_entries.class`).
    ProvEntryClass {
        /// Authored content.
        Content => "content",
        /// A mechanical change (formatting, a rename).
        Mechanical => "mechanical",
        /// Generated content.
        Generated => "generated",
        /// A directory tree.
        Tree => "tree",
    }
}

text_enum! {
    /// How a change relates to what an edge names (`prov_edges.kind`).
    ProvEdgeKind {
        /// The change used it.
        Used => "used",
        /// The change includes it.
        Includes => "includes",
        /// The change supersedes it.
        Supersedes => "supersedes",
        /// The change redacts it.
        Redacts => "redacts",
    }
}

/// One change to record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvChangeInput {
    /// Stable external identifier for the change (commit OID or logical change id).
    pub change_id: String,
    /// Monotonic revision number within `(change_id, domain)`.
    pub rev: i32,
    /// Classification of the change (`edit`, `derive`, `land`, `revert`, `import`).
    pub kind: ProvChangeKind,
    /// Namespace/domain (`git:<source>`, `data:<ref>`, etc.).
    pub domain: String,
    /// Agent identifier that authored or recorded the change.
    pub agent_id: String,
    /// Execution identifier associated with the change, if recorded inside an execution.
    pub execution_id: Option<String>,
    /// Mission task id associated with the change, if any.
    pub task_id: Option<i64>,
    /// Grading preset id active when the change was made, if any.
    pub preset_id: Option<String>,
    /// Model label recorded for attribution, if any.
    pub model_label: Option<String>,
    /// Transcript reference linking back to the archived session message, if any.
    pub transcript_ref: Option<String>,
    /// How attribution was determined (`host`, `inferred`, `imported`).
    pub attributed: ProvAttributionSource,
    /// The tree digest before the change.
    pub base: String,
    /// The tree digest after it.
    pub result: String,
    /// Capture boundary at which the change was recorded (`checkpoint`, `submit`, `land`, `job`, `backfill`).
    pub boundary: ProvBoundary,
    /// Timestamp in Unix epoch milliseconds.
    pub at_ms: i64,
}

/// One path a change touched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvEntryInput {
    /// Domain-relative path touched by the change.
    pub path: String,
    /// The content digest before (`None`: the path was absent).
    pub before: Option<String>,
    /// The content digest after (`None`: the change removed it).
    pub after: Option<String>,
    /// Byte size after the change, if present.
    pub size: Option<i64>,
    /// Classification of the file/tree entry (`content`, `mechanical`, `generated`, `tree`).
    pub class: ProvEntryClass,
    /// The recorded change (its id) this content came from.
    pub origin: Option<i64>,
}

/// One edge from the change being recorded to what it names.
#[derive(Debug, Clone, PartialEq)]
pub struct ProvEdgeInput {
    /// Relationship kind (`used`, `includes`, `supersedes`, `redacts`).
    pub kind: ProvEdgeKind,
    /// A change's `change_id`, a tree digest or a content digest.
    pub dst: String,
    /// Free-form detail (`{}` when there is none).
    pub detail: Value,
    /// When; `None`: the change's own `at_ms`.
    pub at_ms: Option<i64>,
}

/// A recorded change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvChangeRecord {
    /// Primary key id in `prov_changes`.
    pub id: i64,
    /// External change identifier (`change_id`).
    pub change_id: String,
    /// Revision number within `change_id`.
    pub rev: i32,
    /// Classification of the change (`edit`, `derive`, `land`, `revert`, `import`).
    pub kind: ProvChangeKind,
    /// Namespace/domain (`git:<source>`, `data:<ref>`, etc.).
    pub domain: String,
    /// Agent identifier recorded for the change.
    pub agent_id: String,
    /// Execution identifier associated with the change, if any.
    pub execution_id: Option<String>,
    /// Mission task id associated with the change, if any.
    pub task_id: Option<i64>,
    /// Grading preset id recorded for the change, if any.
    pub preset_id: Option<String>,
    /// Model label recorded for the change, if any.
    pub model_label: Option<String>,
    /// Transcript reference linking to archived context, if any.
    pub transcript_ref: Option<String>,
    /// How attribution was determined (`host`, `inferred`, `imported`).
    pub attributed: ProvAttributionSource,
    /// Tree digest before the change.
    pub base: String,
    /// Tree/commit digest produced by the change.
    pub result: String,
    /// Capture boundary at which the change was recorded.
    pub boundary: ProvBoundary,
    /// Recorded timestamp in Unix epoch milliseconds.
    pub at_ms: i64,
}

/// A recorded entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvEntryRecord {
    /// Foreign key referencing `prov_changes.id`.
    pub change: i64,
    /// Domain-relative path touched by the change.
    pub path: String,
    /// Content digest before the change (`None` if created).
    pub before: Option<String>,
    /// Content digest after the change (`None` if deleted).
    pub after: Option<String>,
    /// Byte size after the change, if present.
    pub size: Option<i64>,
    /// Classification of the entry (`content`, `mechanical`, `generated`, `tree`).
    pub class: ProvEntryClass,
    /// Upstream `prov_changes.id` that introduced this content, if known.
    pub origin: Option<i64>,
}

/// A recorded edge.
#[derive(Debug, Clone, PartialEq)]
pub struct ProvEdgeRecord {
    /// Primary key id in `prov_edges`.
    pub id: i64,
    /// Relationship kind (`used`, `includes`, `supersedes`, `redacts`).
    pub kind: ProvEdgeKind,
    /// Source `prov_changes.id`.
    pub src: i64,
    /// Target identifier (change id, tree digest, or content digest).
    pub dst: String,
    /// Structured metadata attached to the edge.
    pub detail: Value,
    /// Recorded timestamp in Unix epoch milliseconds.
    pub at_ms: i64,
}

/// Which way [`PostgresStore::prov_blast_radius`] walks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProvDirection {
    /// To the changes that depend on the start: what it affects.
    Forward,
    /// To the changes the start depends on: where it came from.
    Backward,
}

/// How one change was reached from the one before it on its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProvLink {
    /// Through an edge of this kind.
    Edge(ProvEdgeKind),
    /// Through an entry's `origin`.
    Origin,
}

/// One change in a blast radius.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvBlastRadiusNode {
    /// Primary key id in `prov_changes`.
    pub id: i64,
    /// External change identifier (`change_id`).
    pub change_id: String,
    /// Revision number of the reached change.
    pub rev: i32,
    /// Agent identifier attributed to this change.
    pub agent_id: String,
    /// Steps from the start (1: a direct dependency or dependent).
    pub depth: i32,
    /// The ids from the start to this change, both included: one shortest
    pub path: Vec<i64>,
    /// The link of the path's last step.
    pub via: ProvLink,
}

const CHANGE_COLUMNS: &str = "c.id, c.change_id, c.rev, c.kind, c.domain, c.agent_id, \
     c.execution_id, c.task_id, c.preset_id, c.model_label, c.transcript_ref, c.attributed, \
     c.base, c.result, c.boundary, c.at_ms";

fn change_record(row: &Row) -> Result<ProvChangeRecord, StoreError> {
    Ok(ProvChangeRecord {
        id: row.get(0),
        change_id: row.get(1),
        rev: row.get(2),
        kind: row.get::<_, String>(3).parse()?,
        domain: row.get(4),
        agent_id: row.get(5),
        execution_id: row.get(6),
        task_id: row.get(7),
        preset_id: row.get(8),
        model_label: row.get(9),
        transcript_ref: row.get(10),
        attributed: row.get::<_, String>(11).parse()?,
        base: row.get(12),
        result: row.get(13),
        boundary: row.get::<_, String>(14).parse()?,
        at_ms: row.get(15),
    })
}

fn change_json(change: &ProvChangeInput) -> Value {
    json!({
        "change_id": change.change_id,
        "rev": change.rev,
        "kind": change.kind.as_str(),
        "domain": change.domain,
        "agent_id": change.agent_id,
        "execution_id": change.execution_id,
        "task_id": change.task_id,
        "preset_id": change.preset_id,
        "model_label": change.model_label,
        "transcript_ref": change.transcript_ref,
        "attributed": change.attributed.as_str(),
        "base": change.base,
        "result": change.result,
        "boundary": change.boundary.as_str(),
        "at_ms": change.at_ms,
    })
}

fn entry_json(entry: &ProvEntryInput) -> Value {
    json!({
        "path": entry.path,
        "before": entry.before,
        "after": entry.after,
        "size": entry.size,
        "class": entry.class.as_str(),
        "origin": entry.origin,
    })
}

fn edge_json(edge: &ProvEdgeInput) -> Value {
    let mut object = Map::new();
    object.insert("kind".into(), edge.kind.as_str().into());
    object.insert("dst".into(), edge.dst.clone().into());
    object.insert("detail".into(), edge.detail.clone());
    if let Some(at_ms) = edge.at_ms {
        object.insert("at_ms".into(), at_ms.into());
    }
    Value::Object(object)
}

const STEP_FORWARD: &str = "\
with f(id) as (select unnest($1::bigint[])),
links(src, dst, via) as (
    select f.id, e.src, e.kind
      from f join prov_changes w on w.id = f.id join prov_edges e on e.dst = w.change_id
    union all
    select f.id, e.src, e.kind
      from f join prov_changes w on w.id = f.id join prov_edges e on e.dst = w.result
    union all
    select f.id, e.src, e.kind
      from f join prov_entries n on n.change = f.id and n.after is not null
      join prov_edges e on e.dst = n.after
    union all
    select f.id, n.change, 'origin'
      from f join prov_entries n on n.origin = f.id
)
select distinct on (dst) src, dst, via from links order by dst, src, via";

const STEP_BACKWARD: &str = "\
with f(id) as (select unnest($1::bigint[])),
links(src, dst, via) as (
    select f.id, c.id, e.kind
      from f join prov_edges e on e.src = f.id join prov_changes c on c.change_id = e.dst
    union all
    select f.id, c.id, e.kind
      from f join prov_edges e on e.src = f.id join prov_changes c on c.result = e.dst
    union all
    select f.id, n.change, e.kind
      from f join prov_edges e on e.src = f.id join prov_entries n on n.after = e.dst
    union all
    select f.id, n.origin, 'origin'
      from f join prov_entries n on n.change = f.id and n.origin is not null
)
select distinct on (dst) src, dst, via from links order by dst, src, via";

struct Reached {
    depth: i32,
    parent: i64,
    via: String,
}

fn entry_record(row: &Row) -> Result<ProvEntryRecord, StoreError> {
    Ok(ProvEntryRecord {
        change: row.get(0),
        path: row.get(1),
        before: row.get(2),
        after: row.get(3),
        size: row.get(4),
        class: row.get::<_, String>(5).parse()?,
        origin: row.get(6),
    })
}

fn edge_record_at(row: &Row, off: usize) -> Result<ProvEdgeRecord, StoreError> {
    Ok(ProvEdgeRecord {
        id: row.get(off),
        kind: row.get::<_, String>(off + 1).parse()?,
        src: row.get(off + 2),
        dst: row.get(off + 3),
        detail: row.get(off + 4),
        at_ms: row.get(off + 5),
    })
}

impl PostgresStore {
    fn query_changes(
        &self,
        suffix: &str,
        params: &crate::Params<'_>,
    ) -> Result<Vec<ProvChangeRecord>, StoreError> {
        self.query_vec(
            &format!("select {CHANGE_COLUMNS} from prov_changes c {suffix}"),
            params,
            change_record,
        )
    }

    fn query_change_opt(
        &self,
        suffix: &str,
        params: &crate::Params<'_>,
    ) -> Result<Option<ProvChangeRecord>, StoreError> {
        self.query_opt(
            &format!("select {CHANGE_COLUMNS} from prov_changes c {suffix}"),
            params,
        )?
        .as_ref()
        .map(change_record)
        .transpose()
    }

    /// Record `change` with its `entries` and `edges` atomically, returning its id.
    pub fn record_change(
        &self,
        change: &ProvChangeInput,
        entries: &[ProvEntryInput],
        edges: &[ProvEdgeInput],
    ) -> Result<i64, StoreError> {
        let entries = Value::Array(entries.iter().map(entry_json).collect());
        let edges = Value::Array(edges.iter().map(edge_json).collect());
        self.query_scalar(
            "select spawn_prov_record_change($1, $2, $3)",
            &[&change_json(change), &entries, &edges],
        )
    }

    /// Change recorded as `(change_id, rev)`.
    pub fn prov_change(
        &self,
        change_id: &str,
        rev: i32,
    ) -> Result<Option<ProvChangeRecord>, StoreError> {
        self.query_change_opt("where c.change_id = $1 and c.rev = $2", &[&change_id, &rev])
    }

    /// Change recorded with `id`.
    pub fn prov_change_by_id(&self, id: i64) -> Result<Option<ProvChangeRecord>, StoreError> {
        self.query_change_opt("where c.id = $1", &[&id])
    }

    /// Changes that touched `path`, oldest first.
    pub fn prov_changes_for_path(&self, path: &str) -> Result<Vec<ProvChangeRecord>, StoreError> {
        self.query_changes(
            "where c.id in (select n.change from prov_entries n where n.path = $1) order by c.at_ms, c.id",
            &[&path],
        )
    }

    /// Changes made by `agent_id`, oldest first.
    pub fn prov_changes_for_agent(
        &self,
        agent_id: &str,
    ) -> Result<Vec<ProvChangeRecord>, StoreError> {
        self.query_changes("where c.agent_id = $1 order by c.at_ms, c.id", &[&agent_id])
    }

    /// Changes made in `execution_id`, oldest first.
    pub fn prov_changes_for_execution(
        &self,
        execution_id: &str,
    ) -> Result<Vec<ProvChangeRecord>, StoreError> {
        self.query_changes(
            "where c.execution_id = $1 order by c.at_ms, c.id",
            &[&execution_id],
        )
    }

    /// Entries of `change`, by path.
    pub fn prov_entries(&self, change: i64) -> Result<Vec<ProvEntryRecord>, StoreError> {
        self.query_vec(
            "select change, path, before, after, size, class, origin from prov_entries where change = $1 order by path",
            &[&change],
            entry_record,
        )
    }

    /// Edges of `change`, in recorded order.
    pub fn prov_edges(&self, change: i64) -> Result<Vec<ProvEdgeRecord>, StoreError> {
        self.query_vec(
            "select id, kind, src, dst, detail, at_ms from prov_edges where src = $1 order by id",
            &[&change],
            |row| edge_record_at(row, 0),
        )
    }

    /// Breadth-first blast radius of `id` up to `max_depth`.
    pub fn prov_blast_radius(
        &self,
        id: i64,
        direction: ProvDirection,
        max_depth: u16,
    ) -> Result<Vec<ProvBlastRadiusNode>, StoreError> {
        let step = match direction {
            ProvDirection::Forward => STEP_FORWARD,
            ProvDirection::Backward => STEP_BACKWARD,
        };
        let (reached, rows) = self.in_ro_tx(|tx| {
            let stmt = tx.prepare(step).map_err(|e| crate::backend(&e))?;
            let mut reached = HashMap::<i64, Reached>::new();
            let mut order = Vec::new();
            let mut frontier = vec![id];
            for depth in 1..=i32::from(max_depth) {
                if frontier.is_empty() {
                    break;
                }
                let mut next = Vec::new();
                for row in tx
                    .query(&stmt, &[&frontier])
                    .map_err(|e| crate::backend(&e))?
                {
                    let target: i64 = row.get(1);
                    if target == id || reached.contains_key(&target) {
                        continue;
                    }
                    reached.insert(
                        target,
                        Reached {
                            depth,
                            parent: row.get(0),
                            via: row.get(2),
                        },
                    );
                    order.push(target);
                    next.push(target);
                }
                next.sort_unstable();
                frontier = next;
            }
            let rows = tx
                .query(
                    "select id, change_id, rev, agent_id from prov_changes where id = any($1)",
                    &[&order],
                )
                .map_err(|e| crate::backend(&e))?;
            Ok((reached, rows))
        })?;
        let mut nodes = rows
            .iter()
            .map(|row| {
                let node: i64 = row.get(0);
                let at = &reached[&node];
                let mut path = vec![node];
                let mut back = node;
                while back != id {
                    back = reached[&back].parent;
                    path.push(back);
                }
                path.reverse();
                Ok(ProvBlastRadiusNode {
                    id: node,
                    change_id: row.get(1),
                    rev: row.get(2),
                    agent_id: row.get(3),
                    depth: at.depth,
                    path,
                    via: if at.via == "origin" {
                        ProvLink::Origin
                    } else {
                        ProvLink::Edge(at.via.parse()?)
                    },
                })
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        nodes.sort_by_key(|node| (node.depth, node.id));
        Ok(nodes)
    }
}

/// Recorded change summary with `git1:` result mapped through `spawn_commit_now`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvRecorded {
    /// Primary key id in `prov_changes`.
    pub id: i64,
    /// External change identifier (`change_id`).
    pub change_id: String,
    /// Revision number within `change_id`.
    pub rev: i32,
    /// Classification of the change.
    pub kind: ProvChangeKind,
    /// Current mapped `result` digest (`None` if dropped).
    pub result_now: Option<String>,
}

/// Attribution facts read for one task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvTaskFacts {
    /// Agent assigned to the task.
    pub agent_id: String,
    /// Grading preset id recorded on the task, if any.
    pub preset_id: Option<String>,
    /// Model label resolved from `grading_presets`, if any.
    pub model_label: Option<String>,
}

const RESULT_NAMES: &str = "\
with given(r) as (select $1::text),
names(r) as (
    select r from given
    union
    select 'git1:' || spawn_commit_now(substr(r, 6)) from given
     where r like 'git1:%' and spawn_commit_now(substr(r, 6)) is not null
    union
    select 'git1:' || m.old from given, spawn_commit_map m
     where r like 'git1:%' and m.new = lower(substr(r, 6))
)";

/// Latest recorded change in a data-ref domain with total revision count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvHead {
    /// Latest recorded change (`rev desc, id desc`).
    pub head: ProvChangeRecord,
    /// Total revisions recorded in the domain.
    pub revisions: i64,
}

/// One `supersedes` edge of a `land` change paired with its source change.
#[derive(Debug, Clone, PartialEq)]
pub struct ProvSupersedes {
    /// The `supersedes` edge.
    pub edge: ProvEdgeRecord,
    /// The `land` change that emitted `edge`.
    pub src: ProvChangeRecord,
}

impl PostgresStore {
    /// Changes whose `result` matches `result` (mapped both ways for `git1:` commits).
    pub fn prov_changes_for_result(
        &self,
        result: &str,
    ) -> Result<Vec<ProvChangeRecord>, StoreError> {
        self.query_vec(
            &format!("{RESULT_NAMES} select {CHANGE_COLUMNS} from prov_changes c where c.result in (select r from names) order by c.at_ms, c.id"),
            &[&result],
            change_record,
        )
    }

    /// Changes recorded for `task_id`, oldest first.
    pub fn prov_changes_for_task(&self, task_id: i64) -> Result<Vec<ProvChangeRecord>, StoreError> {
        self.query_changes("where c.task_id = $1 order by c.at_ms, c.id", &[&task_id])
    }

    /// Recorded changes in `domain`, by id, with `git1:` results mapped.
    pub fn prov_recorded(&self, domain: &str) -> Result<Vec<ProvRecorded>, StoreError> {
        self.query_vec(
            "select c.id, c.change_id, c.rev, c.kind, case when c.result like 'git1:%' then 'git1:' || spawn_commit_now(substr(c.result, 6)) else c.result end from prov_changes c where c.domain = $1 order by c.id",
            &[&domain],
            |row| {
                Ok(ProvRecorded {
                    id: row.get(0),
                    change_id: row.get(1),
                    rev: row.get(2),
                    kind: row.get::<_, String>(3).parse()?,
                    result_now: row.get(4),
                })
            },
        )
    }

    /// Entries of `ids`, ordered by change and path.
    pub fn prov_entries_of(&self, ids: &[i64]) -> Result<Vec<ProvEntryRecord>, StoreError> {
        self.query_vec(
            "select change, path, before, after, size, class, origin from prov_entries where change = any($1) order by change, path",
            &[&ids],
            entry_record,
        )
    }

    /// History of `path` (and optional folded `tree` entry) in `domain`, oldest first.
    pub fn prov_path_history(
        &self,
        domain: &str,
        path: &str,
        folded: Option<&str>,
    ) -> Result<Vec<(ProvChangeRecord, ProvEntryRecord)>, StoreError> {
        self.query_vec(
            &format!("select {CHANGE_COLUMNS}, n.path, n.before, n.after, n.size, n.class, n.origin from prov_entries n join prov_changes c on c.id = n.change where c.domain = $1 and (n.path = $2 or (n.class = 'tree' and n.path = $3)) order by c.at_ms, c.id"),
            &[&domain, &path, &folded],
            |row| {
                let change = change_record(row)?;
                let entry = ProvEntryRecord {
                    change: change.id,
                    path: row.get(16),
                    before: row.get(17),
                    after: row.get(18),
                    size: row.get(19),
                    class: row.get::<_, String>(20).parse()?,
                    origin: row.get(21),
                };
                Ok((change, entry))
            },
        )
    }

    /// Agent of each execution in `ids` from its `execution.started` event.
    pub fn prov_execution_agents(
        &self,
        ids: &[String],
    ) -> Result<HashMap<String, String>, StoreError> {
        Ok(self
            .query_map(
                "select distinct on (execution_id) execution_id, agent_id from spawn_events where event_name = 'execution.started' and execution_id = any($1) order by execution_id, id",
                &[&ids],
                |row| (row.get(0), row.get(1)),
            )?
            .into_iter()
            .collect())
    }

    /// Attribution facts for tasks in `ids`.
    pub fn prov_task_facts(&self, ids: &[i64]) -> Result<HashMap<i64, ProvTaskFacts>, StoreError> {
        Ok(self
            .query_map(
                "select t.id, t.agent_id, t.preset_id, p.model_label from mission_tasks t left join grading_presets p on p.preset_id = t.preset_id where t.id = any($1)",
                &[&ids],
                |row| {
                    (
                        row.get(0),
                        ProvTaskFacts {
                            agent_id: row.get(1),
                            preset_id: row.get(2),
                            model_label: row.get(3),
                        },
                    )
                },
            )?
            .into_iter()
            .collect())
    }

    /// Every task of `agents`: `(agent_id, task_id, created_at_ms)`.
    pub fn prov_agent_tasks(
        &self,
        agents: &[String],
    ) -> Result<Vec<(String, i64, i64)>, StoreError> {
        self.query_map(
            "select agent_id, id, created_at_ms from mission_tasks where agent_id = any($1) order by agent_id, created_at_ms, id",
            &[&agents],
            |row| (row.get(0), row.get(1), row.get(2)),
        )
    }

    /// Every change in `domain`, newest first (`rev desc, id desc`).
    pub fn prov_domain_changes(&self, domain: &str) -> Result<Vec<ProvChangeRecord>, StoreError> {
        self.query_changes(
            "where c.domain = $1 order by c.rev desc, c.id desc",
            &[&domain],
        )
    }

    /// Latest change in `domain`, if any.
    pub fn prov_head(&self, domain: &str) -> Result<Option<ProvChangeRecord>, StoreError> {
        self.query_change_opt(
            "where c.domain = $1 order by c.rev desc, c.id desc limit 1",
            &[&domain],
        )
    }

    /// Latest change and revision count for every domain starting with `prefix`.
    pub fn prov_heads(&self, prefix: &str) -> Result<Vec<ProvHead>, StoreError> {
        self.query_vec(
            &format!(
                "select {CHANGE_COLUMNS}, n.revisions \
                   from (select distinct on (domain) id, domain from prov_changes where starts_with(domain, $1) order by domain, rev desc, id desc) h \
                   join prov_changes c on c.id = h.id \
                   join (select domain, count(*) as revisions from prov_changes where starts_with(domain, $1) group by domain) n on n.domain = c.domain \
                  order by c.domain collate \"C\""
            ),
            &[&prefix],
            |row| Ok(ProvHead { head: change_record(row)?, revisions: row.get(16) }),
        )
    }

    /// Changes with an edge to `dst` paired with edge kind, oldest first.
    pub fn prov_changes_using(
        &self,
        dst: &str,
    ) -> Result<Vec<(ProvChangeRecord, ProvEdgeKind)>, StoreError> {
        self.query_vec(
            &format!("select {CHANGE_COLUMNS}, e.kind from (select distinct src, kind from prov_edges where dst = $1) e join prov_changes c on c.id = e.src order by c.at_ms, c.id, e.kind"),
            &[&dst],
            |row| Ok((change_record(row)?, row.get::<_, String>(16).parse()?)),
        )
    }

    /// Dispatcher-authored brief of each task in `ids` from its first `task.assigned`.
    pub fn prov_task_briefs(&self, ids: &[i64]) -> Result<HashMap<i64, String>, StoreError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let ids: Vec<String> = ids.iter().map(ToString::to_string).collect();
        Ok(self
            .query_map(
                "select distinct on (x.r ->> 'id') (x.r ->> 'id')::bigint, x.r ->> 'brief' \
                   from (select e.id, e.kind -> 'detail' -> 'record' as r from spawn_events e \
                          where e.session_id = 'session_control' and e.event_name = 'control.recorded' \
                            and e.kind -> 'detail' -> 'record' ->> 'type' = 'task.assigned' \
                            and e.kind -> 'detail' -> 'record' ->> 'id' = any($1)) x \
                  where jsonb_typeof(x.r -> 'brief') = 'string' order by x.r ->> 'id', x.id",
                &[&ids],
                |row| (row.get(0), row.get(1)),
            )?
            .into_iter()
            .collect())
    }

    /// `land` changes with a task in `domain` (or all `git:` domains when `None`).
    pub fn prov_land_changes(
        &self,
        domain: Option<&str>,
    ) -> Result<Vec<ProvChangeRecord>, StoreError> {
        self.query_changes(
            "where c.kind = 'land' and c.task_id is not null and case when $1::text is null then starts_with(c.domain, 'git:') else c.domain = $1 end order by c.id",
            &[&domain],
        )
    }

    /// `supersedes` edges leaving `land` changes in `domain` (or all `git:` domains).
    pub fn prov_land_supersedes(
        &self,
        domain: Option<&str>,
    ) -> Result<Vec<ProvSupersedes>, StoreError> {
        self.query_vec(
            &format!("select {CHANGE_COLUMNS}, e.id, e.kind, e.src, e.dst, e.detail, e.at_ms from prov_edges e join prov_changes c on c.id = e.src where e.kind = 'supersedes' and c.kind = 'land' and case when $1::text is null then starts_with(c.domain, 'git:') else c.domain = $1 end order by e.id"),
            &[&domain],
            |row| Ok(ProvSupersedes { src: change_record(row)?, edge: edge_record_at(row, 16)? }),
        )
    }

    /// Changes matching `ids`, keyed by id.
    pub fn prov_changes_by_ids(
        &self,
        ids: &[i64],
    ) -> Result<HashMap<i64, ProvChangeRecord>, StoreError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        Ok(self
            .query_changes("where c.id = any($1)", &[&ids])?
            .into_iter()
            .map(|c| (c.id, c))
            .collect())
    }
}
