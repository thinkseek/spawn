//! Context bundle bounds & eviction contract matrix on real PostgreSQL.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;
use spawn_core::coord::{
    Canonical, ContextBundle, DecisionRecord, Evidence, Fact, FileLockLease, HandoffPacket,
    Invariant, LeaseMode, LeasePath, RECORD_CAP, RepoPath, Sha256, Sibling, Subject, Supersedes,
    TaskContract, Text,
};
use spawn_core::id::CommitId;
use spawn_core::port::StoreError;
use spawn_postgres::PostgresStore;
use spawn_postgres::testing::TestSchema;

use crate::coord_store::bundle::{Folded, MAX_BUNDLE_FACTS, Omitted, fold, keep, pages};

pub(crate) const SOURCE: &str = "/tmp/spawn-bundle-repo";
const CONTRACT: &[u8] = include_bytes!("../../../spawn-core/testdata/context-v1/task-contract.ctx");
const PACKET: &[u8] = include_bytes!("../../../spawn-core/testdata/context-v1/handoff-packet.ctx");

pub(crate) struct Mission {
    pub(crate) store: PostgresStore,
    pub(crate) id: i64,
    schema: TestSchema,
}

impl Mission {
    pub(crate) fn new(case: &str) -> Self {
        let schema = TestSchema::new(case);
        let store = schema.store();
        let id = store
            .mission_add("bundle", &json!([SOURCE]), "human")
            .expect("mission");
        Self { store, id, schema }
    }

    fn admin(&self) -> postgres::Client {
        let mut c = postgres::Client::connect(self.schema.url(), postgres::NoTls).expect("owner");
        c.batch_execute(&format!("set search_path to {}", self.schema.name()))
            .expect("sp");
        c
    }

    pub(crate) fn task(&self, worker: &str) -> i64 {
        self.store
            .task_assign(self.id, "ephemeral", worker, worker, "default")
            .expect("task")
    }

    pub(crate) fn contract(
        &self,
        task: i64,
        leases: impl IntoIterator<Item = FileLockLease>,
    ) -> Sha256 {
        let mut c = TaskContract::decode(CONTRACT).expect("contract");
        c.task = task;
        c.mission = self.id;
        c.source = Text::new(SOURCE).expect("src");
        c.leases = leases.into_iter().collect();
        self.store.task_contract(&c).expect("contracted");
        c.digest().expect("digest")
    }

    pub(crate) fn contract_with_bundle(
        &self,
        task: i64,
        leases: impl IntoIterator<Item = FileLockLease>,
        bundle: Sha256,
    ) -> Sha256 {
        let mut c = TaskContract::decode(CONTRACT).expect("contract");
        c.task = task;
        c.mission = self.id;
        c.source = Text::new(SOURCE).expect("src");
        c.leases = leases.into_iter().collect();
        c.context.bundle = bundle;
        self.store.task_contract(&c).expect("contracted");
        c.digest().expect("digest")
    }

    pub(crate) fn holder(
        &self,
        worker: &str,
        leases: impl IntoIterator<Item = FileLockLease>,
    ) -> i64 {
        let t = self.task(worker);
        self.contract(t, leases);
        t
    }

    pub(crate) fn release_leases(&self, task: i64) {
        let held = self
            .store
            .task_contract_held(task)
            .expect("r")
            .expect("held");
        let mut next = held.contract;
        next.revision = next.revision.checked_add(1).expect("rev");
        next.leases = BTreeSet::new();
        self.store.task_contract(&next).expect("release");
    }

    pub(crate) fn reporter(&self, worker: &str, facts: &[Fact], open: bool) -> i64 {
        let task = self.task(worker);
        let contract = self.contract(task, []);
        self.store.task_delivered(task, 1).expect("del");
        let mut pkt = HandoffPacket::decode(PACKET).expect("pkt");
        pkt.task = task;
        pkt.contract = contract;
        pkt.facts = facts.to_vec();
        assert!(self.store.task_reported_handoff(&pkt).expect("sealed"));
        if !open {
            self.store.task_cancel(task).expect("closed");
        }
        task
    }

    fn decide(&self, n: usize) -> Sha256 {
        let d = DecisionRecord {
            about: Subject::Mission { id: self.id },
            text: Text::new(format!("decision {n}")).expect("txt"),
            supersedes: Supersedes::Nothing {},
        };
        self.store.decision_record(&d).expect("dec");
        d.digest().expect("dig")
    }

    fn damage_handoff(&self, task: i64) {
        let n = self.admin().execute(
            "update spawn_events set kind = jsonb_set(kind, '{detail,record,handoff_digest}', to_jsonb('sha256:' || repeat('0', 64)))
             where session_id = 'session_control' and kind -> 'detail' -> 'record' ->> 'type' = 'task.reported'
               and kind -> 'detail' -> 'record' ->> 'id' = $1",
            &[&task.to_string()],
        ).expect("dmg");
        assert_eq!(n, 1);
    }

    fn damage_lease(&self, task: i64) {
        self.admin().execute(
            "insert into coord_leases (source, kind, path, mode, task, revision) values ($1, 'dir', 'zz/../damaged', 'shared', $2, 1)",
            &[&SOURCE, &task],
        ).expect("dmg");
    }

    pub(crate) fn fold(&self, task: i64) -> Folded {
        fold(&self.store, self.id, task, invariants()).expect("folds")
    }
}

fn invariants() -> BTreeSet<Invariant> {
    TaskContract::decode(CONTRACT).expect("c").invariants
}

fn fact(family: &str, n: usize) -> Fact {
    Fact {
        claim: Text::new(format!("{family} {n}")).expect("claim"),
        evidence: Evidence::Check {
            name: Text::new("check").expect("name"),
            commit: CommitId::new("c".repeat(40)).expect("c"),
            passed: true,
        },
    }
}
fn facts(family: &str, count: usize) -> Vec<Fact> {
    (0..count).map(|n| fact(family, n)).collect()
}
fn by_digest(fs: &[Fact]) -> Vec<Sha256> {
    fs.iter()
        .map(|f| f.digest().expect("d"))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub(crate) fn leases(area: &str, count: usize) -> Vec<FileLockLease> {
    (0..count)
        .map(|n| FileLockLease {
            path: LeasePath::File(RepoPath::new(format!("{area}/{n:04}.rs")).expect("p")),
            mode: LeaseMode::Shared,
        })
        .collect()
}
fn siblings_of(task: i64, ls: &[FileLockLease]) -> Vec<Sibling> {
    ls.iter()
        .map(|l| Sibling {
            task,
            lease: l.clone(),
        })
        .collect()
}
fn length(b: &ContextBundle) -> usize {
    spawn_core::coord::MAGIC.len() + serde_json::to_vec(b).expect("j").len()
}
fn within_cap(f: &Folded) {
    assert!(f.bundle.encode().expect("enc").len() <= RECORD_CAP);
    f.bundle.digest().expect("dig");
    assert_eq!(
        f.facts.keys().copied().collect::<BTreeSet<_>>(),
        f.bundle.facts
    );
}

#[test]
fn bundle_pages_fit_and_decision_cas_pinning_matrix() {
    // 1. Lazy paging only reads a page when its first item is taken and stops on error.
    let offsets = |taken: usize| {
        let mut read = Vec::new();
        let items: Vec<usize> = pages(3, |off, lim| {
            read.push(off);
            Ok((off..(off + lim).min(10)).collect())
        })
        .take(taken)
        .collect::<Result<_, _>>()
        .expect("pages");
        assert_eq!(items, (0..taken.min(10)).collect::<Vec<_>>());
        read
    };
    assert_eq!(
        (offsets(0), offsets(3), offsets(4), offsets(10), offsets(20)),
        (
            vec![],
            vec![0],
            vec![0, 3],
            vec![0, 3, 6, 9],
            vec![0, 3, 6, 9]
        )
    );
    let mut err_it = pages(2, |off, _| {
        if off == 0 {
            Ok(vec![1, 2])
        } else {
            Err(StoreError::Backend("damaged".into()))
        }
    });
    assert!(matches!(
        (err_it.next(), err_it.next()),
        (Some(Ok(1)), Some(Ok(2)))
    ));
    assert!(
        matches!(err_it.next(), Some(Err(e)) if e.to_string().contains("damaged"))
            && err_it.next().is_none()
    );

    // 2. Full fit: keeps all decisions, sibling leases (excluding self), facts, through_event, and CAS keep + pin.
    let m = Mission::new("bundle_fits");
    let target = m.task("target");
    let decs: BTreeSet<Sha256> = (0..3).map(|n| m.decide(n)).collect();
    let held = leases("a", 2);
    let holder = m.holder("holder", held.clone());
    m.contract(target, leases("t", 2));
    let rep = [facts("one", 3), facts("two", 2)];
    m.reporter("one", &rep[0], true);
    m.reporter("two", &rep[1], false);
    let f = m.fold(target);
    within_cap(&f);
    let all_facts: BTreeMap<Sha256, Fact> = rep
        .iter()
        .flatten()
        .map(|x| (x.digest().expect("d"), x.clone()))
        .collect();
    assert_eq!(
        (
            f.omitted,
            f.bundle.decisions.clone(),
            f.bundle.siblings.clone(),
            f.facts.clone()
        ),
        (
            Omitted::default(),
            decs.clone(),
            siblings_of(holder, &held).into_iter().collect(),
            all_facts
        )
    );
    assert_eq!(
        (
            f.bundle.mission,
            f.bundle.goal,
            f.bundle.invariants.clone(),
            f.decisions.keys().copied().collect::<BTreeSet<_>>()
        ),
        (m.id, Sha256::of(b"bundle"), invariants(), decs.clone())
    );
    let newest: i64 = m.admin().query_one("select max(id) from spawn_events where session_id='session_control' and kind->'detail'->'record'->>'type'='task.reported'", &[]).expect("max").get(0);
    assert!(f.bundle.through_event >= newest);
    let theirs = m.fold(holder);
    assert!(
        theirs.bundle.siblings.iter().all(|s| s.task != holder)
            && theirs.bundle.siblings.iter().any(|s| s.task == target)
    );

    let scratch =
        std::env::temp_dir().join(format!("spawn-bundle-dec-{}-{target}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    let cas = crate::coord_store::cas::ContextCas::new(
        spawn_cas::Store::open(scratch.join("cas")).expect("cas"),
    );
    let kept = keep(&cas, &f).expect("keep");
    assert_eq!(kept.first().copied(), f.bundle.digest().ok());
    let mut c = TaskContract::decode(CONTRACT).expect("c");
    c.task = target;
    assert_eq!(super::revision::publish(&cas, &c, &kept), None);
    let pins = cas.pinned(target).expect("pins");
    for d in &decs {
        assert_eq!(Sha256::of(&cas.get(d).expect("g").expect("some")), *d);
        assert!(pins.iter().any(|p| p.to_string() == d.to_string()));
    }
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn bundle_eviction_order_ranking_max_facts_and_short_circuit_matrix() {
    // 1. Siblings past cap: all facts dropped, oldest sibling leases kept tightly, unread damaged tail ignored.
    let m1 = Mission::new("bundle_siblings");
    let t1 = m1.task("target");
    let decs1: BTreeSet<_> = (0..16).map(|n| m1.decide(n)).collect();
    let (l_a, l_b) = (leases("a", 900), leases("b", 900));
    let (older, newer) = (
        m1.holder("older", l_a.clone()),
        m1.holder("newer", l_b.clone()),
    );
    let all_sibs = [siblings_of(older, &l_a), siblings_of(newer, &l_b)].concat();
    let open1 = m1.reporter("open", &facts("open", 150), true);
    m1.reporter("closed", &facts("closed", 150), false);
    let f1 = m1.fold(t1);
    within_cap(&f1);
    let kept1 = f1.bundle.siblings.len();
    assert!(
        kept1 > 256
            && kept1 < all_sibs.len() - 256
            && f1.facts.is_empty()
            && f1.bundle.decisions == decs1
    );
    assert_eq!(
        f1.bundle.siblings,
        all_sibs[..kept1].iter().cloned().collect()
    );
    let mut plus1 = f1.bundle.clone();
    plus1.siblings.insert(all_sibs[kept1].clone());
    assert!(length(&plus1) > RECORD_CAP);
    assert_eq!(
        f1.omitted,
        Omitted {
            facts: 300,
            siblings: all_sibs.len() - kept1,
            decisions: 0
        }
    );
    m1.damage_handoff(open1);
    m1.damage_lease(newer);
    let f1_again = m1.fold(t1);
    assert_eq!(
        (f1_again.bundle, f1_again.omitted.siblings),
        (f1.bundle, f1.omitted.siblings + 1)
    );

    // 2. Decisions past cap: all siblings & facts dropped, smallest decision digests kept, unread damaged tail ignored.
    let m2 = Mission::new("bundle_decisions");
    let t2 = m2.task("target");
    let decs2: Vec<_> = (0..900)
        .map(|n| m2.decide(n))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let (h2, o2) = (
        m2.holder("holder", leases("a", 10)),
        m2.reporter("open", &facts("open", 20), true),
    );
    let f2 = m2.fold(t2);
    within_cap(&f2);
    let k2 = f2.bundle.decisions.len();
    assert!(k2 > 800 && k2 < 900 && f2.bundle.siblings.is_empty() && f2.facts.is_empty());
    assert_eq!(f2.bundle.decisions, decs2[..k2].iter().copied().collect());
    let mut plus2 = f2.bundle.clone();
    plus2.decisions.insert(decs2[k2]);
    assert!(
        length(&plus2) > RECORD_CAP
            && f2.omitted
                == Omitted {
                    facts: 20,
                    siblings: 10,
                    decisions: 900 - k2
                }
    );
    m2.damage_handoff(o2);
    m2.damage_lease(h2);
    assert_eq!(m2.fold(t2).omitted.siblings, 11);
}

#[test]
fn bundle_fact_ranking_and_max_facts_short_circuit_contract() {
    // 3. Fact ranking (open > newest closed > older closed, deduped across handoffs) + MAX_BUNDLE_FACTS short-circuit.
    let m3 = Mission::new("bundle_ranked");
    let t3 = m3.task("target");
    for n in 0..16 {
        m3.decide(n);
    }
    let l3 = leases("a", 700);
    m3.holder("holder", l3);
    let newest = facts("newest", 150);
    let nd = by_digest(&newest);
    let first = (0..10_000)
        .map(|n| fact("shared", n))
        .find(|f| f.digest().expect("d") < nd[0])
        .expect("lo");
    let last = (0..10_000)
        .map(|n| fact("shared", n))
        .find(|f| f.digest().expect("d") > *nd.last().expect("hi"))
        .expect("hi");
    let open3 = [facts("open", 150), vec![first.clone(), last.clone()]].concat();
    let older3 = facts("older", 150);
    m3.reporter("open", &open3, true);
    m3.reporter("older", &older3, false);
    m3.reporter(
        "newest",
        &[newest.clone(), vec![first, last]].concat(),
        false,
    );
    let ranked = [by_digest(&open3), by_digest(&newest), by_digest(&older3)].concat();
    let f3 = m3.fold(t3);
    within_cap(&f3);
    let k3 = f3.facts.len();
    assert!(k3 > 152 && k3 < 302 && f3.bundle.facts == ranked[..k3].iter().copied().collect());
    let mut plus3 = f3.bundle.clone();
    plus3.facts.insert(ranked[k3]);
    assert!(
        length(&plus3) > RECORD_CAP
            && f3.omitted
                == Omitted {
                    facts: 452 - k3,
                    siblings: 0,
                    decisions: 0
                }
    );

    let m4 = Mission::new("bundle_max_facts");
    let t4 = m4.task("target");
    let rep4: Vec<_> = (0..40)
        .map(|n| {
            let fs = facts(&format!("task {n}"), 16);
            (m4.reporter(&format!("task {n}"), &fs, true), fs)
        })
        .collect();
    let ranked4: Vec<_> = rep4
        .iter()
        .rev()
        .flat_map(|(_, fs)| by_digest(fs))
        .collect();
    let f4 = m4.fold(t4);
    within_cap(&f4);
    assert_eq!(
        f4.bundle.facts,
        ranked4[..MAX_BUNDLE_FACTS].iter().copied().collect()
    );
    assert_eq!(
        f4.omitted,
        Omitted {
            facts: 640 - MAX_BUNDLE_FACTS,
            siblings: 0,
            decisions: 0
        }
    );
    m4.damage_handoff(rep4[0].0);
    let f4_again = m4.fold(t4);
    assert_eq!((f4_again.bundle, f4_again.omitted), (f4.bundle, f4.omitted));
}
