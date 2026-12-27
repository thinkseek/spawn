//! D6 CAS snapshot ledger, atomic ref CAS (`spawn_refs`), ref log, and GC fencing identity.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use postgres::Row;
use serde::{Deserialize, Serialize};
use spawn_core::port::StoreError;

use crate::PostgresStore;

macro_rules! sql_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $($(#[$vmeta:meta])* $var:ident => $str:literal),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $($(#[$vmeta])* $var),+
        }

        impl $name {
            /// Wire/database string representation.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$var => $str),+
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = StoreError;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                match text {
                    $($str => Ok(Self::$var),)+
                    other => Err(StoreError::Backend(format!(
                        concat!("unknown ", stringify!($name), ": {:?}"),
                        other
                    ))),
                }
            }
        }
    };
}

sql_enum! {
    /// Classification of a ref row in `spawn_refs` and `spawn_ref_log`.
    pub enum RefKind {
        /// Protected project main line.
        Main => "main",
        /// Task or feature branch.
        Branch => "branch",
        /// Background WIP flush ref.
        Wip => "wip",
        /// Immutable tag ref.
        Tag => "tag",
    }
}

sql_enum! {
    /// Reachability lifecycle state of a `spawn_snapshots` row.
    pub enum SnapshotState {
        /// Snapshot metadata is active.
        Live => "live",
        /// Snapshot was garbage-collected.
        Collected => "collected",
    }
}

/// Row in `spawn_snapshots`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRow {
    /// Canonical `sha256:<64 hex>` snapshot digest.
    pub id: String,
    /// Deterministic 40-hex projected Git commit OID.
    pub git_oid: String,
    /// Root `spawn-tree-v1` digest.
    pub tree: String,
    /// Parent snapshot digests in first-parent order.
    pub parents: Vec<String>,
    /// Project that first recorded this snapshot.
    pub project: String,
    /// Lifecycle state (`live` or `collected`).
    pub state: SnapshotState,
    /// Creation timestamp (ms).
    pub created_at_ms: i64,
}

/// Row in `spawn_refs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefRow {
    /// Project name.
    pub project: String,
    /// Reference name.
    pub name: String,
    /// Ref classification.
    pub kind: RefKind,
    /// Target `spawn_snapshots.id`.
    pub snapshot: String,
    /// Last update timestamp (ms).
    pub updated_at_ms: i64,
}

/// Row in the append-only `spawn_ref_log` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefLogRow {
    /// Monotonic log sequence number.
    pub seq: i64,
    /// Project name.
    pub project: String,
    /// Reference name.
    pub name: String,
    /// Ref classification.
    pub kind: RefKind,
    /// Previous snapshot (`None` on creation).
    pub old_snapshot: Option<String>,
    /// New snapshot digest.
    pub new_snapshot: String,
    /// Transition reason.
    pub reason: String,
    /// Transition timestamp (ms).
    pub at_ms: i64,
}

/// Live PostgreSQL cluster/database/schema identity for `spawn-cas` GC fencing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbIdentity {
    /// Cluster `system_identifier` from `pg_control_system()`.
    pub db_system_id: String,
    /// Database OID for `current_database()`.
    pub db_oid: u32,
    /// Active schema name from `current_schema()`.
    pub schema_name: String,
}

/// One row of [`PostgresStore::record_snapshots`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRecordRow {
    /// Canonical `sha256:<64 hex>` snapshot digest.
    pub id: String,
    /// Deterministic 40-hex projected Git commit OID.
    pub git_oid: String,
    /// Canonical `spawn-tree-v1` root digest.
    pub tree: String,
    /// Parent snapshot digests in first-parent order.
    pub parents: Vec<String>,
    /// Project recording the row.
    pub project: String,
    /// Creation timestamp (ms).
    pub created_at_ms: i64,
}

macro_rules! snap_cols {
    () => {
        "id, git_oid, tree, parents, project, state, created_at_ms"
    };
}

macro_rules! walk_cte {
    () => {
        "with recursive walk(id) as ( \
           select unnest($1::text[]) union \
           select p from walk w join spawn_snapshots s on s.id = w.id \
            cross join lateral unnest(s.parents) as p) "
    };
}

const SNAPSHOT_RECORD_CHUNK: usize = 1_000;

const RECORD_SNAPSHOTS_SQL: &str = "select spawn_snapshot_record( \
        item.value ->> 'id', item.value ->> 'git_oid', item.value ->> 'tree', \
        coalesce((select array_agg(parent) from jsonb_array_elements_text(item.value -> 'parents') as parent), '{}'::text[]), \
        item.value ->> 'project', (item.value ->> 'created_at_ms')::bigint) \
    from jsonb_array_elements($1::jsonb) with ordinality as item(value, ord) order by item.ord";

const CHECKPOINT_GC_ROOTS_SQL: &str = "select snapshot_digest, tree_digest, parent_snapshot_digest, \
    context_bundle_digest, transcript_tail_digest from spawn_remote_checkpoints";

fn snapshot_row(row: &Row) -> Result<SnapshotRow, StoreError> {
    Ok(SnapshotRow {
        id: row.get(0),
        git_oid: row.get(1),
        tree: row.get(2),
        parents: row.get(3),
        project: row.get(4),
        state: row.get::<_, String>(5).parse()?,
        created_at_ms: row.get(6),
    })
}

fn ref_row(row: &Row) -> Result<RefRow, StoreError> {
    Ok(RefRow {
        project: row.get(0),
        name: row.get(1),
        kind: row.get::<_, String>(2).parse()?,
        snapshot: row.get(3),
        updated_at_ms: row.get(4),
    })
}

fn ref_log_row(row: &Row) -> Result<RefLogRow, StoreError> {
    Ok(RefLogRow {
        seq: row.get(0),
        project: row.get(1),
        name: row.get(2),
        kind: row.get::<_, String>(3).parse()?,
        old_snapshot: row.get(4),
        new_snapshot: row.get(5),
        reason: row.get(6),
        at_ms: row.get(7),
    })
}

impl PostgresStore {
    pg_methods! {
        /// Idempotently record a D6 CAS snapshot row (`spawn_snapshot_record`).
        pub fn record_snapshot(&self, id: &str, git_oid: &str, tree: &str, parents: &[String], project: &str, created_at_ms: i64) -> Result<String, StoreError> {
            query_scalar("select spawn_snapshot_record($1, $2, $3, $4, $5, $6)", &id, &git_oid, &tree, &parents, &project, &created_at_ms)
        }
        /// Atomically compare-and-swap a non-main ref (`spawn_ref_cas`).
        pub fn cas_ref(&self, project: &str, name: &str, kind: RefKind, expected: Option<&str>, new_snapshot: &str, reason: &str) -> Result<i64, StoreError> {
            query_scalar("select spawn_ref_cas($1, $2, $3, $4, $5, $6)", &project, &name, &kind.as_str(), &expected, &new_snapshot, &reason)
        }
        /// Atomically advance or bootstrap a `main` ref (`spawn_ref_land_main`).
        pub fn land_main_ref(&self, project: &str, name: &str, expected_base: Option<&str>, new_snapshot: &str, task_id: Option<i64>, reason: &str) -> Result<i64, StoreError> {
            query_scalar("select spawn_ref_land_main($1, $2, $3, $4, $5, $6)", &project, &name, &expected_base, &new_snapshot, &task_id, &reason)
        }
        /// Whether `task_id` is `landing` on an accepted gate verdict bound to `project`.
        pub fn task_landing_bound(&self, project: &str, task_id: i64) -> Result<bool, StoreError> {
            query_scalar("select spawn_task_landing_bound($1, $2)", &project, &task_id)
        }
        /// Retire all live `spawn_refs` rows for `project` (`spawn_ref_retire_project`).
        pub fn retire_project_refs(&self, project: &str, reason: &str) -> Result<i32, StoreError> {
            query_scalar("select spawn_ref_retire_project($1, $2)", &project, &reason)
        }
    }

    /// Atomically retire live `spawn_refs` for `project` and bootstrap `main` at
    /// `new_snapshot` in one transaction so `main` is never left absent on failure.
    pub fn resync_project_main_ref(
        &self,
        project: &str,
        new_snapshot: &str,
        reason: &str,
    ) -> Result<(i32, i64), StoreError> {
        self.in_tx(|tx| {
            let retired: i32 = tx
                .query_one(
                    "select spawn_ref_retire_project($1, $2)",
                    &[&project, &reason],
                )
                .map_err(|e| crate::backend(&e))?
                .get(0);
            let seq: i64 = tx
                .query_one(
                    "select spawn_ref_land_main($1, 'main', null, $2, null, $3)",
                    &[&project, &new_snapshot, &reason],
                )
                .map_err(|e| crate::backend(&e))?
                .get(0);
            Ok((retired, seq))
        })
    }

    /// Fetch a snapshot row by its canonical digest.
    pub fn get_snapshot(&self, id: &str) -> Result<Option<SnapshotRow>, StoreError> {
        self.query_opt(
            concat!(
                "select ",
                snap_cols!(),
                " from spawn_snapshots where id = $1"
            ),
            &[&id],
        )?
        .as_ref()
        .map(snapshot_row)
        .transpose()
    }

    /// Fetch a snapshot row by its projected 40-hex Git commit OID.
    pub fn get_snapshot_by_oid(&self, git_oid: &str) -> Result<Option<SnapshotRow>, StoreError> {
        self.query_opt(
            concat!(
                "select ",
                snap_cols!(),
                " from spawn_snapshots where git_oid = $1"
            ),
            &[&git_oid],
        )?
        .as_ref()
        .map(snapshot_row)
        .transpose()
    }

    /// Fetch snapshot rows among `git_oids` in one query.
    pub fn snapshots_by_oids(&self, git_oids: &[String]) -> Result<Vec<SnapshotRow>, StoreError> {
        self.query_vec(
            concat!(
                "select ",
                snap_cols!(),
                " from spawn_snapshots where git_oid = any($1)"
            ),
            &[&git_oids],
            snapshot_row,
        )
    }

    /// Fetch snapshot rows among canonical `ids` in one query.
    pub fn snapshots_by_ids(&self, ids: &[String]) -> Result<Vec<SnapshotRow>, StoreError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.query_vec(
            concat!(
                "select ",
                snap_cols!(),
                " from spawn_snapshots where id = any($1)"
            ),
            &[&ids],
            snapshot_row,
        )
    }

    /// Whether `target` is reachable from `roots` following snapshot `parents`.
    pub fn snapshot_reaches(&self, roots: &[String], target: &str) -> Result<bool, StoreError> {
        if roots.is_empty() {
            return Ok(false);
        }
        if roots.iter().any(|root| root == target) {
            return Ok(true);
        }
        self.query_scalar(
            concat!(
                walk_cte!(),
                "select exists (select 1 from walk where id = $2)"
            ),
            &[&roots, &target],
        )
    }

    /// Transitive parent digest closure of `roots`.
    pub fn reachable_snapshots(&self, roots: &[String]) -> Result<Vec<String>, StoreError> {
        if roots.is_empty() {
            return Ok(Vec::new());
        }
        self.query_map(
            concat!(walk_cte!(), "select id from walk"),
            &[&roots],
            |r| r.get(0),
        )
    }

    /// Snapshot rows in the transitive parent closure of `roots`.
    pub fn reachable_snapshot_rows(
        &self,
        roots: &[String],
    ) -> Result<Vec<SnapshotRow>, StoreError> {
        if roots.is_empty() {
            return Ok(Vec::new());
        }
        self.query_vec(
            concat!(
                walk_cte!(),
                "select s.",
                snap_cols!(),
                " from spawn_snapshots s join walk w on w.id = s.id"
            ),
            &[&roots],
            snapshot_row,
        )
    }

    /// Idempotently record `rows` in chunked statements inside one transaction.
    pub fn record_snapshots(&self, rows: &[SnapshotRecordRow]) -> Result<Vec<String>, StoreError> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let payloads = rows
            .chunks(SNAPSHOT_RECORD_CHUNK)
            .map(|chunk| {
                serde_json::to_value(chunk)
                    .map_err(|error| StoreError::Rejected(format!("snapshot rows: {error}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let parents: HashSet<&str> = rows
            .iter()
            .flat_map(|row| row.parents.iter().map(String::as_str))
            .collect();
        self.with_statement(
            &mut self.lock(),
            RECORD_SNAPSHOTS_SQL,
            |client, statement| {
                let mut transaction = client.transaction()?;
                let mut ids = Vec::with_capacity(rows.len());
                for (chunk, payload) in rows.chunks(SNAPSHOT_RECORD_CHUNK).zip(&payloads) {
                    let answered = transaction.query(statement, &[payload])?;
                    if answered.len() != chunk.len() {
                        return Ok(Err(format!(
                            "snapshot rows: {} ids answered for {} rows",
                            answered.len(),
                            chunk.len()
                        )));
                    }
                    for (row, answer) in chunk.iter().zip(&answered) {
                        let id: String = answer.get(0);
                        if id != row.id && parents.contains(row.id.as_str()) {
                            let child = rows
                                .iter()
                                .find(|child| child.parents.contains(&row.id))
                                .map_or("", |child| child.id.as_str());
                            return Ok(Err(format!(
                                "snapshot {child} names parent {}, which is recorded as {id} \
                                 (git_oid {}); no row of the batch is recorded",
                                row.id, row.git_oid
                            )));
                        }
                        ids.push(id);
                    }
                }
                transaction.commit()?;
                Ok(Ok(ids))
            },
        )?
        .map_err(StoreError::Rejected)
    }

    /// List live refs in `spawn_refs`, optionally filtered to `project`.
    pub fn list_refs(&self, project: Option<&str>) -> Result<Vec<RefRow>, StoreError> {
        self.query_vec(
            "select project, name, kind, snapshot, updated_at_ms from spawn_refs \
             where ($1::text is null or project = $1) order by project, name",
            &[&project],
            ref_row,
        )
    }

    /// List every project with a live ref or recorded snapshot.
    pub fn list_d6_projects(&self) -> Result<Vec<String>, StoreError> {
        self.query_map(
            "select distinct project from spawn_refs union select distinct project from spawn_snapshots order by project",
            &[],
            |row| row.get(0),
        )
    }

    /// List every non-null digest column of `spawn_remote_checkpoints` as GC blob roots.
    pub fn list_remote_checkpoint_gc_roots(&self) -> Result<Vec<String>, StoreError> {
        let rows = self.query(CHECKPOINT_GC_ROOTS_SQL, &[])?;
        let mut roots = Vec::new();
        for row in &rows {
            for index in 0..5usize {
                if let Some(digest) = row.get::<_, Option<String>>(index) {
                    roots.push(digest);
                }
            }
        }
        Ok(roots)
    }

    /// Typed GC root classification for `spawn_remote_checkpoints`.
    pub fn list_remote_checkpoint_gc_roots_typed(
        &self,
    ) -> Result<spawn_cas::ExtraGcRoots, StoreError> {
        let rows = self.query(CHECKPOINT_GC_ROOTS_SQL, &[])?;
        let mut extra = spawn_cas::ExtraGcRoots::default();
        for row in &rows {
            for index in 0..5usize {
                if let Some(text) = row.get::<_, Option<String>>(index) {
                    let digest = spawn_cas::Digest::parse(&text).map_err(|error| {
                        StoreError::Backend(format!("invalid checkpoint digest {text:?}: {error}"))
                    })?;
                    match index {
                        0 | 2 => extra.snapshots.push(digest),
                        1 => extra.trees.push(digest),
                        _ => extra.blobs.push(digest),
                    }
                }
            }
        }
        Ok(extra)
    }

    /// List `spawn_ref_log` entries strictly after `after_seq`.
    pub fn list_ref_log_after(&self, after_seq: i64) -> Result<Vec<RefLogRow>, StoreError> {
        self.query_vec(
            "select seq, project, name, kind, old_snapshot, new_snapshot, reason, at_ms \
               from spawn_ref_log where seq > $1 order by seq",
            &[&after_seq],
            ref_log_row,
        )
    }

    /// List up to `limit` newest `spawn_ref_log` entries for one `project`, newest first.
    pub fn list_ref_log_for_project(
        &self,
        project: &str,
        limit: usize,
    ) -> Result<Vec<RefLogRow>, StoreError> {
        let cap = i64::try_from(limit).unwrap_or(i64::MAX);
        self.query_vec(
            "select seq, project, name, kind, old_snapshot, new_snapshot, reason, at_ms \
               from spawn_ref_log where project = $1 order by seq desc limit $2",
            &[&project, &cap],
            ref_log_row,
        )
    }

    /// List distinct projects that have any row in `spawn_ref_log`.
    pub fn list_ref_log_projects(&self) -> Result<Vec<String>, StoreError> {
        self.query_map(
            "select distinct project from spawn_ref_log order by project",
            &[],
            |row| row.get(0),
        )
    }

    /// Highest committed `spawn_ref_log.seq`, or `0` when empty.
    pub fn latest_ref_log_seq(&self) -> Result<u64, StoreError> {
        let latest: i64 =
            self.query_scalar("select coalesce(max(seq), 0) from spawn_ref_log", &[])?;
        u64::try_from(latest)
            .map_err(|_| StoreError::Backend(format!("negative spawn_ref_log seq: {latest}")))
    }

    /// Mark unreferenced `live` snapshots as `collected`.
    pub fn mark_snapshots_collected(&self, ids: &[String]) -> Result<i32, StoreError> {
        if ids.is_empty() {
            return Ok(0);
        }
        self.query_scalar("select spawn_snapshot_mark_collected($1)", &[&ids])
    }

    /// Live PostgreSQL cluster, database OID, and active schema identity for GC fencing.
    pub fn database_identity(&self) -> Result<DbIdentity, StoreError> {
        let row = self.query_one(
            "select (select system_identifier::text from pg_control_system()), \
                    (select oid::bigint from pg_database where datname = current_database()), \
                    current_schema()::text",
            &[],
        )?;
        let oid_raw: i64 = row.get(1);
        let db_oid = u32::try_from(oid_raw)
            .map_err(|_| StoreError::Backend(format!("invalid pg_database oid: {oid_raw}")))?;
        let schema_name = row
            .get::<_, Option<String>>(2)
            .ok_or_else(|| StoreError::Backend("current_schema() returned null".to_string()))?;
        Ok(DbIdentity {
            db_system_id: row.get(0),
            db_oid,
            schema_name,
        })
    }
}
