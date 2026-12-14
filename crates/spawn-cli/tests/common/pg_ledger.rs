use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use spawn_cas::{Digest, GitOid};
use spawn_host::{D6RefKind, D6StoreError, LedgerRef, LedgerSnapshot, RefLedger};
use spawn_postgres::{PostgresStore, RefKind, SnapshotRow};

fn le(e: impl std::fmt::Display) -> D6StoreError {
    D6StoreError::Ledger(e.to_string())
}

fn ds(v: &[Digest]) -> Vec<String> {
    v.iter().map(Digest::to_string).collect()
}

pub struct TestPgRefLedger(pub Arc<PostgresStore>);

impl TestPgRefLedger {
    const fn to_pg(k: D6RefKind) -> RefKind {
        match k {
            D6RefKind::Main => RefKind::Main,
            D6RefKind::Branch => RefKind::Branch,
            D6RefKind::Wip => RefKind::Wip,
            D6RefKind::Tag => RefKind::Tag,
        }
    }

    const fn from_pg(k: RefKind) -> D6RefKind {
        match k {
            RefKind::Main => D6RefKind::Main,
            RefKind::Branch => D6RefKind::Branch,
            RefKind::Wip => D6RefKind::Wip,
            RefKind::Tag => D6RefKind::Tag,
        }
    }

    fn parse(r: SnapshotRow) -> Result<LedgerSnapshot, D6StoreError> {
        let parents = r
            .parents
            .iter()
            .map(|s| Digest::parse(s))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(LedgerSnapshot {
            id: Digest::parse(&r.id)?,
            git_oid: GitOid::parse_hex(&r.git_oid)?,
            tree: Digest::parse(&r.tree)?,
            parents,
            project: r.project,
            created_at_ms: r.created_at_ms,
        })
    }

    fn map_rows(rows: Vec<SnapshotRow>) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        rows.into_iter()
            .map(|r| Self::parse(r).map(|s| (s.id.clone(), s)))
            .collect()
    }
}

impl RefLedger for TestPgRefLedger {
    fn record_snapshot(
        &self,
        id: &Digest,
        oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        proj: &str,
        ms: i64,
    ) -> Result<Digest, D6StoreError> {
        let (is, os, ts, ps) = (id.to_string(), oid.to_hex(), tree.to_string(), ds(parents));
        Ok(Digest::parse(
            &self
                .0
                .record_snapshot(&is, &os, &ts, &ps, proj, ms)
                .map_err(le)?,
        )?)
    }

    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.0
            .get_snapshot(&id.to_string())
            .map_err(le)?
            .map(Self::parse)
            .transpose()
    }

    fn get_snapshot_by_oid(&self, oid: &GitOid) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        self.0
            .get_snapshot_by_oid(&oid.to_hex())
            .map_err(le)?
            .map(Self::parse)
            .transpose()
    }

    fn snapshots_by_ids(
        &self,
        ids: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        Self::map_rows(self.0.snapshots_by_ids(&ds(ids)).map_err(le)?)
    }

    fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> {
        self.0
            .snapshot_reaches(&ds(roots), &target.to_string())
            .map_err(le)
    }

    fn reachable_snapshots(&self, roots: &[Digest]) -> Result<HashSet<Digest>, D6StoreError> {
        self.0
            .reachable_snapshots(&ds(roots))
            .map_err(le)?
            .into_iter()
            .map(|id| Digest::parse(&id).map_err(le))
            .collect()
    }

    fn reachable_snapshot_rows(
        &self,
        roots: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        Self::map_rows(self.0.reachable_snapshot_rows(&ds(roots)).map_err(le)?)
    }

    fn cas_ref(
        &self,
        proj: &str,
        name: &str,
        kind: D6RefKind,
        exp: Option<&Digest>,
        new_s: &Digest,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        let (e, ns) = (exp.map(Digest::to_string), new_s.to_string());
        u64::try_from(
            self.0
                .cas_ref(proj, name, Self::to_pg(kind), e.as_deref(), &ns, reason)
                .map_err(le)?,
        )
        .map_err(|_| le("neg"))
    }

    fn land_main_ref(
        &self,
        proj: &str,
        name: &str,
        exp: Option<&Digest>,
        new_s: &Digest,
        task: Option<i64>,
        reason: &str,
    ) -> Result<u64, D6StoreError> {
        let (e, ns) = (exp.map(Digest::to_string), new_s.to_string());
        u64::try_from(
            self.0
                .land_main_ref(proj, name, e.as_deref(), &ns, task, reason)
                .map_err(le)?,
        )
        .map_err(|_| le("neg"))
    }

    fn list_refs(&self, proj: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        self.0
            .list_refs(proj)
            .map_err(le)?
            .into_iter()
            .map(|r| {
                Ok(LedgerRef {
                    project: r.project,
                    name: r.name,
                    kind: Self::from_pg(r.kind),
                    snapshot: Digest::parse(&r.snapshot)?,
                    updated_at_ms: r.updated_at_ms,
                })
            })
            .collect()
    }

    fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
        self.0.list_d6_projects().map_err(le)
    }

    fn retire_project_refs(&self, proj: &str, reason: &str) -> Result<usize, D6StoreError> {
        usize::try_from(self.0.retire_project_refs(proj, reason).map_err(le)?)
            .map_err(|_| le("neg"))
    }
}
