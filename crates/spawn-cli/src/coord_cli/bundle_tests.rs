//! The bundle's bounds, through the production fold ([`fold`]) on a real
//! PostgreSQL (`SPAWN_TEST_DATABASE_URL`):
//!
//! - its canonical bytes fit `RECORD_CAP` however much the mission holds,
//!   and as tightly as its order allows: the next item would not fit;
//! - each list keeps a prefix of its order (decisions by digest, siblings'
//!   leases from the oldest task, facts best first: an open task's before a
//!   closed one's, then the newest handoff's, then by digest, each fact
//!   once), and a list after one cut short gets nothing: the facts go
//!   first, then the newest siblings' leases, then decisions, every one
//!   left out counted;
//! - at most `MAX_BUNDLE_FACTS` facts are named;
//! - the store is read no further than the bundle keeps (and one page
//!   more): a page is read only when its first item is taken ([`pages`]),
//!   and once a fold has been checked, a lease that does not parse, or a
//!   handoff whose bytes do not rebuild to its recorded digest, past that
//!   point leaves the next fold as it was: no item past a cut is taken.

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

/// A mission in a schema of its own. The store is dropped before the
/// schema's guard, which drops the schema.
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
            .expect("a mission");
        Self { store, id, schema }
    }

    /// An owner connection in the mission's schema, for what only an older
    /// binary or a damaged log would write.
    fn admin(&self) -> postgres::Client {
        let mut client = postgres::Client::connect(self.schema.url(), postgres::NoTls)
            .expect("the owner connects");
        client
            .batch_execute(&format!("set search_path to {}", self.schema.name()))
            .expect("the schema");
        client
    }

    /// A task of the mission on a worker of its own.
    pub(crate) fn task(&self, worker: &str) -> i64 {
        self.store
            .task_assign(self.id, "ephemeral", worker, worker, "default")
            .expect("a task")
    }

    /// Task `task`'s first contract, the golden one holding `leases`.
    pub(crate) fn contract(
        &self,
        task: i64,
        leases: impl IntoIterator<Item = FileLockLease>,
    ) -> Sha256 {
        let mut contract = TaskContract::decode(CONTRACT).expect("the golden contract");
        contract.task = task;
        contract.mission = self.id;
        contract.source = Text::new(SOURCE).expect("a source");
        contract.leases = leases.into_iter().collect();
        self.store.task_contract(&contract).expect("contracted");
        contract.digest().expect("a digest")
    }

    /// Task `task`'s first contract like [`Mission::contract`], but naming
    /// `bundle` as the context bundle the worker was actually delivered
    /// (its digest kept in the scratch context CAS the drift judgement
    /// reads). The golden contract's own bundle digest is overridden.
    pub(crate) fn contract_with_bundle(
        &self,
        task: i64,
        leases: impl IntoIterator<Item = FileLockLease>,
        bundle: Sha256,
    ) -> Sha256 {
        let mut contract = TaskContract::decode(CONTRACT).expect("the golden contract");
        contract.task = task;
        contract.mission = self.id;
        contract.source = Text::new(SOURCE).expect("a source");
        contract.leases = leases.into_iter().collect();
        contract.context.bundle = bundle;
        self.store.task_contract(&contract).expect("contracted");
        contract.digest().expect("a digest")
    }

    /// A task holding `leases`.
    pub(crate) fn holder(
        &self,
        worker: &str,
        leases: impl IntoIterator<Item = FileLockLease>,
    ) -> i64 {
        let task = self.task(worker);
        self.contract(task, leases);
        task
    }

    /// Publish `task`'s next contract revision with an empty lease set,
    /// releasing every lease its latest revision held through the real
    /// contract path (the schema replaces `coord_leases` per revision).
    /// Used by the Sequence B timing pin after the delivered bundle is
    /// staged, so a fresh fold has room for the fact again.
    pub(crate) fn release_leases(&self, task: i64) {
        let held = self
            .store
            .task_contract_held(task)
            .expect("the held contract read")
            .expect("the task has a held contract");
        let mut next = held.contract;
        next.revision = next
            .revision
            .checked_add(1)
            .expect("the contract revision advances");
        next.leases = BTreeSet::new();
        self.store
            .task_contract(&next)
            .expect("the lease-release contract is accepted");
    }

    /// A task whose handoff is sealed with `facts`, closed after when
    /// `open` is false.
    pub(crate) fn reporter(&self, worker: &str, facts: &[Fact], open: bool) -> i64 {
        let task = self.task(worker);
        let contract = self.contract(task, []);
        self.store.task_delivered(task, 1).expect("delivered");
        let mut packet = HandoffPacket::decode(PACKET).expect("the golden packet");
        packet.task = task;
        packet.contract = contract;
        packet.facts = facts.to_vec();
        assert!(self.store.task_reported_handoff(&packet).expect("sealed"));
        if !open {
            self.store.task_cancel(task).expect("closed");
        }
        task
    }

    /// The `n`-th decision about the mission; its digest.
    fn decide(&self, n: usize) -> Sha256 {
        let decision = DecisionRecord {
            about: Subject::Mission { id: self.id },
            text: Text::new(format!("decision {n}")).expect("a text"),
            supersedes: Supersedes::Nothing {},
        };
        self.store.decision_record(&decision).expect("decided");
        decision.digest().expect("a digest")
    }

    /// Task `task`'s handoff as a damaged log holds it: its record names a
    /// digest its bytes do not rebuild to, so reading it is an error.
    fn damage_handoff(&self, task: i64) {
        let damaged = self
            .admin()
            .execute(
                "update spawn_events set kind = jsonb_set(kind, '{detail,record,handoff_digest}',
                        to_jsonb('sha256:' || repeat('0', 64)))
                  where session_id = 'session_control'
                    and kind -> 'detail' -> 'record' ->> 'type' = 'task.reported'
                    and kind -> 'detail' -> 'record' ->> 'id' = $1",
                &[&task.to_string()],
            )
            .expect("damaged");
        assert_eq!(damaged, 1);
    }

    /// A lease of `task` that does not parse (`..`), sorting after every
    /// other lease of it: reading it is an error.
    fn damage_lease(&self, task: i64) {
        self.admin()
            .execute(
                "insert into coord_leases (source, kind, path, mode, task, revision)
                 values ($1, 'dir', 'zz/../damaged', 'shared', $2, 1)",
                &[&SOURCE, &task],
            )
            .expect("damaged");
    }

    /// Task `task`'s bundle, folded as a contract revision folds it.
    pub(crate) fn fold(&self, task: i64) -> Folded {
        fold(&self.store, self.id, task, invariants()).expect("folds")
    }
}

/// The golden contract's invariants.
fn invariants() -> BTreeSet<Invariant> {
    TaskContract::decode(CONTRACT)
        .expect("the golden contract")
        .invariants
}

/// The `n`-th fact of a family: a check, claimed as `{family} {n}`.
fn fact(family: &str, n: usize) -> Fact {
    Fact {
        claim: Text::new(format!("{family} {n}")).expect("a claim"),
        evidence: Evidence::Check {
            name: Text::new("check").expect("a name"),
            commit: CommitId::new("c".repeat(40)).expect("a commit"),
            passed: true,
        },
    }
}

fn facts(family: &str, count: usize) -> Vec<Fact> {
    (0..count).map(|n| fact(family, n)).collect()
}

/// `facts`' digests in the order one handoff ranks them: by digest.
fn by_digest(facts: &[Fact]) -> Vec<Sha256> {
    let digests: BTreeSet<Sha256> = facts
        .iter()
        .map(|fact| fact.digest().expect("a digest"))
        .collect();
    digests.into_iter().collect()
}

/// Two facts of a `shared` family: one whose digest sorts before every one
/// of `facts`', and one after.
fn bracketing(facts: &[Fact]) -> (Fact, Fact) {
    let digests = by_digest(facts);
    let lowest = *digests.first().expect("a fact");
    let highest = *digests.last().expect("a fact");
    let mut family = (0..).map(|n| fact("shared", n));
    let digest = |fact: &Fact| fact.digest().expect("a digest");
    let first = family
        .clone()
        .find(|fact| digest(fact) < lowest)
        .expect("one before");
    let last = family
        .find(|fact| digest(fact) > highest)
        .expect("one after");
    (first, last)
}

fn shared(path: String) -> FileLockLease {
    FileLockLease {
        path: LeasePath::File(RepoPath::new(path).expect("a path")),
        mode: LeaseMode::Shared,
    }
}

/// `count` shared leases under `area/`, distinct and short.
pub(crate) fn leases(area: &str, count: usize) -> Vec<FileLockLease> {
    (0..count)
        .map(|n| shared(format!("{area}/{n:04}.rs")))
        .collect()
}

/// The siblings `task` is seen to hold by the others.
fn siblings_of(task: i64, leases: &[FileLockLease]) -> Vec<Sibling> {
    leases
        .iter()
        .map(|lease| Sibling {
            task,
            lease: lease.clone(),
        })
        .collect()
}

/// The canonical length of `bundle`, counted past `RECORD_CAP` too.
fn length(bundle: &ContextBundle) -> usize {
    spawn_core::coord::MAGIC.len() + serde_json::to_vec(bundle).expect("JSON").len()
}

/// Every check a folded bundle passes: it encodes within the cap and has
/// a digest, and names exactly the facts it keeps.
fn within_the_cap(folded: &Folded) {
    let bytes = folded.bundle.encode().expect("within the cap");
    assert!(bytes.len() <= RECORD_CAP, "{} bytes", bytes.len());
    folded.bundle.digest().expect("a digest");
    let kept: BTreeSet<Sha256> = folded.facts.keys().copied().collect();
    assert_eq!(kept, folded.bundle.facts);
}

/// The offsets `pages` reads, in pages of 3 from a list of 10, while
/// `taken` items are taken; the items are taken in order.
fn offsets_read(taken: usize) -> Vec<usize> {
    let mut read = Vec::new();
    let items: Vec<usize> = pages(3, |offset, limit| {
        read.push(offset);
        Ok((offset..(offset + limit).min(10)).collect())
    })
    .take(taken)
    .collect::<Result<_, _>>()
    .expect("every page reads");
    assert_eq!(items, (0..taken.min(10)).collect::<Vec<_>>());
    read
}

#[test]
fn a_page_is_read_only_when_its_first_item_is_taken() {
    assert_eq!(offsets_read(0), Vec::<usize>::new());
    assert_eq!(offsets_read(3), [0]);
    assert_eq!(offsets_read(4), [0, 3]);
    // The page at 9 is short: it is the last, and nothing is read after it.
    assert_eq!(offsets_read(10), [0, 3, 6, 9]);
    assert_eq!(offsets_read(20), [0, 3, 6, 9]);
    // A page that fails is said where it falls, and ends the list.
    let mut read = pages(2, |offset, _| match offset {
        0 => Ok(vec![1, 2]),
        _ => Err(StoreError::Backend("damaged".to_string())),
    });
    assert_eq!(read.next(), Some(Ok(1)));
    assert_eq!(read.next(), Some(Ok(2)));
    assert!(matches!(read.next(), Some(Err(error)) if error.contains("damaged")));
    assert_eq!(read.next(), None);
}

#[test]
fn siblings_past_the_cap_leave_out_every_fact_and_the_newest_tasks_leases() {
    let mission = Mission::new("bundle_siblings");
    let target = mission.task("target");
    let decisions: BTreeSet<Sha256> = (0..16).map(|n| mission.decide(n)).collect();
    // Two other tasks hold 1,800 shared leases between them: about 120 KB
    // in the bundle, nearly twice the cap.
    let (first, second) = (leases("a", 900), leases("b", 900));
    let older = mission.holder("older", first.clone());
    let newer = mission.holder("newer", second.clone());
    let all: Vec<Sibling> = [siblings_of(older, &first), siblings_of(newer, &second)].concat();
    // 300 facts, which no room is left for.
    let open = mission.reporter("open", &facts("open", 150), true);
    mission.reporter("closed", &facts("closed", 150), false);
    let folded = mission.fold(target);
    within_the_cap(&folded);
    assert_eq!(folded.bundle.decisions, decisions, "every decision is kept");
    assert!(folded.facts.is_empty(), "every fact goes before any lease");
    // The leases kept are the oldest tasks' first, as many as fit: the
    // next one would not.
    let kept = folded.bundle.siblings.len();
    assert!(kept > 256 && kept < all.len() - 256, "{kept}");
    let expected: BTreeSet<Sibling> = all[..kept].iter().cloned().collect();
    assert_eq!(folded.bundle.siblings, expected);
    let mut one_more = folded.bundle.clone();
    one_more.siblings.insert(all[kept].clone());
    assert!(
        length(&one_more) > RECORD_CAP,
        "one more lease is past the cap"
    );
    assert_eq!(
        folded.omitted,
        Omitted {
            facts: 300,
            siblings: all.len() - kept,
            decisions: 0,
        }
    );
    // Nothing past the cut is read: a handoff that does not rebuild, and a
    // lease that does not parse three pages on, change nothing.
    mission.damage_handoff(open);
    mission.damage_lease(newer);
    let again = mission.fold(target);
    assert_eq!(again.bundle, folded.bundle);
    assert_eq!(again.omitted.siblings, folded.omitted.siblings + 1);
}

#[test]
fn decisions_past_the_cap_leave_out_every_sibling_and_fact() {
    let mission = Mission::new("bundle_decisions");
    let target = mission.task("target");
    // 900 decisions in force: about 66 KB of digests alone.
    let decisions: Vec<Sha256> = {
        let all: BTreeSet<Sha256> = (0..900).map(|n| mission.decide(n)).collect();
        all.into_iter().collect()
    };
    let holder = mission.holder("holder", leases("a", 10));
    let open = mission.reporter("open", &facts("open", 20), true);
    let folded = mission.fold(target);
    within_the_cap(&folded);
    // The decisions kept are the smallest digests, as many as fit.
    let kept = folded.bundle.decisions.len();
    assert!(kept > 800 && kept < 900, "{kept}");
    let expected: BTreeSet<Sha256> = decisions[..kept].iter().copied().collect();
    assert_eq!(folded.bundle.decisions, expected);
    let mut one_more = folded.bundle.clone();
    one_more.decisions.insert(decisions[kept]);
    assert!(
        length(&one_more) > RECORD_CAP,
        "one more decision is past the cap"
    );
    assert!(folded.bundle.siblings.is_empty() && folded.facts.is_empty());
    assert_eq!(
        folded.omitted,
        Omitted {
            facts: 20,
            siblings: 10,
            decisions: 900 - kept,
        }
    );
    // No lease and no handoff is read once the decisions are cut.
    mission.damage_handoff(open);
    mission.damage_lease(holder);
    let again = mission.fold(target);
    assert_eq!(again.bundle, folded.bundle);
    assert_eq!(again.omitted.siblings, 11);
}

#[test]
fn facts_go_lowest_ranked_first_when_the_siblings_leave_some_room() {
    let mission = Mission::new("bundle_ranked");
    let target = mission.task("target");
    for n in 0..16 {
        mission.decide(n);
    }
    // 700 leases: about two thirds of the cap.
    let held = leases("a", 700);
    let holder = mission.holder("holder", held.clone());
    // The open task reported first; two closed tasks after it. Two facts
    // the open task and the newest closed one both hold rank as the open
    // task's and count once: in the newest handoff, one sorts before its
    // other facts (were it counted again, one fewer would fit) and one
    // after them (were it ranked there, it would be cut).
    let newest = facts("newest", 150);
    let (first, last) = bracketing(&newest);
    let both = [first, last];
    let open: Vec<Fact> = [facts("open", 150), both.to_vec()].concat();
    mission.reporter("open", &open, true);
    let older = facts("older", 150);
    mission.reporter("older", &older, false);
    mission.reporter("newest", &[newest.clone(), both.to_vec()].concat(), false);
    let ranked: Vec<Sha256> = [by_digest(&open), by_digest(&newest), by_digest(&older)].concat();
    assert_eq!(ranked.len(), 452);
    let folded = mission.fold(target);
    within_the_cap(&folded);
    let siblings: BTreeSet<Sibling> = siblings_of(holder, &held).into_iter().collect();
    assert_eq!(folded.bundle.siblings, siblings, "every lease is kept");
    assert_eq!(folded.bundle.decisions.len(), 16);
    // The facts kept are the best ranked, as many as fit: all of the open
    // task's, then the newest closed handoff's; the next would not fit.
    let kept = folded.facts.len();
    assert!(kept > 152 && kept < 302, "{kept}");
    let expected: BTreeSet<Sha256> = ranked[..kept].iter().copied().collect();
    assert_eq!(folded.bundle.facts, expected);
    let mut one_more = folded.bundle.clone();
    one_more.facts.insert(ranked[kept]);
    assert!(
        length(&one_more) > RECORD_CAP,
        "one more fact is past the cap"
    );
    assert_eq!(
        folded.omitted,
        Omitted {
            facts: 452 - kept,
            siblings: 0,
            decisions: 0,
        }
    );
}

#[test]
fn at_most_max_bundle_facts_are_named_and_no_handoff_past_them_is_read() {
    let mission = Mission::new("bundle_max_facts");
    let target = mission.task("target");
    // 40 open tasks, 16 facts each: 640 facts, which would fit the cap.
    let reported: Vec<(i64, Vec<Fact>)> = (0..40)
        .map(|n| {
            let family = format!("task {n}");
            let facts = facts(&family, 16);
            (mission.reporter(&family, &facts, true), facts)
        })
        .collect();
    // The newest handoffs rank first: the oldest 8, the third page of
    // handoffs, are past the 512th fact.
    let ranked: Vec<Sha256> = reported
        .iter()
        .rev()
        .flat_map(|(_, facts)| by_digest(facts))
        .collect();
    let folded = mission.fold(target);
    within_the_cap(&folded);
    let expected: BTreeSet<Sha256> = ranked[..MAX_BUNDLE_FACTS].iter().copied().collect();
    assert_eq!(folded.bundle.facts, expected);
    assert_eq!(
        folded.omitted,
        Omitted {
            facts: 640 - MAX_BUNDLE_FACTS,
            siblings: 0,
            decisions: 0,
        }
    );
    // The oldest handoff, on the page after the 512th fact's, is never read.
    mission.damage_handoff(reported[0].0);
    let again = mission.fold(target);
    assert_eq!(
        (again.bundle, again.omitted),
        (folded.bundle, folded.omitted)
    );
}

#[test]
fn a_bundle_that_fits_names_everything_and_leaves_nothing_out() {
    let mission = Mission::new("bundle_fits");
    let target = mission.task("target");
    let decisions: BTreeSet<Sha256> = (0..3).map(|n| mission.decide(n)).collect();
    let held = leases("a", 2);
    let holder = mission.holder("holder", held.clone());
    // The target's own leases are no sibling of it.
    mission.contract(target, leases("t", 2));
    let reported = [facts("one", 3), facts("two", 2)];
    mission.reporter("one", &reported[0], true);
    mission.reporter("two", &reported[1], false);
    let folded = mission.fold(target);
    within_the_cap(&folded);
    assert_eq!(folded.omitted, Omitted::default());
    assert!(!folded.omitted.any());
    assert_eq!(folded.bundle.decisions, decisions);
    let siblings: BTreeSet<Sibling> = siblings_of(holder, &held).into_iter().collect();
    assert_eq!(folded.bundle.siblings, siblings);
    let all: BTreeMap<Sha256, Fact> = reported
        .iter()
        .flatten()
        .map(|fact| (fact.digest().expect("a digest"), fact.clone()))
        .collect();
    assert_eq!(folded.facts, all);
    assert_eq!(folded.bundle.mission, mission.id);
    assert_eq!(folded.bundle.goal, Sha256::of(b"bundle"));
    assert_eq!(folded.bundle.invariants, invariants());
    // It folds the log through the newest handoff at least.
    let newest = mission
        .admin()
        .query_one(
            "select max(id) from spawn_events where session_id = 'session_control'
               and kind -> 'detail' -> 'record' ->> 'type' = 'task.reported'",
            &[],
        )
        .expect("the reports")
        .get::<_, i64>(0);
    assert!(folded.bundle.through_event >= newest);
    // A task folds the same mission without its own leases.
    let theirs = mission.fold(holder);
    assert!(theirs.bundle.siblings.iter().all(|s| s.task != holder));
    assert!(theirs.bundle.siblings.iter().any(|s| s.task == target));
}

/// A fold reads the record of every decision its bundle names, and
/// [`keep`] puts each one in the context store beside the bundle and the
/// facts, so a worker reads what its bundle names and its task's pin holds
/// them all.
#[test]
fn every_decision_a_bundle_names_is_kept_beside_it() {
    let mission = Mission::new("bundle_decisions_kept");
    let target = mission.task("target");
    let decisions: BTreeSet<Sha256> = (0..3).map(|n| mission.decide(n)).collect();
    let folded = mission.fold(target);
    assert_eq!(folded.bundle.decisions, decisions, "all three are named");
    assert_eq!(
        folded.decisions.keys().copied().collect::<BTreeSet<_>>(),
        decisions,
        "and each one's record is read"
    );
    let scratch = std::env::temp_dir().join(format!(
        "spawn-bundle-decisions-{}-{target}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&scratch);
    let cas = crate::coord_store::cas::ContextCas::new(
        spawn_cas::Store::open(scratch.join("cas")).expect("a store"),
    );
    let kept = keep(&cas, &folded).expect("kept");
    assert_eq!(
        kept.first().copied(),
        folded.bundle.digest().ok(),
        "the bundle first"
    );
    for digest in &decisions {
        assert!(kept.contains(digest), "{digest} is kept");
        let held = cas.get(digest).expect("read").expect("held");
        assert_eq!(Sha256::of(&held), *digest);
    }
    // Pinned under the task with them, as a contract revision pins them.
    let mut contract = TaskContract::decode(CONTRACT).expect("the golden contract");
    contract.task = target;
    assert_eq!(super::revision::publish(&cas, &contract, &kept), None);
    let pins = cas.pinned(target).expect("its pin");
    for digest in &decisions {
        let text = digest.to_string();
        assert!(
            pins.iter().any(|pin| pin.to_string() == text),
            "{digest} is pinned"
        );
    }
    let _ = std::fs::remove_dir_all(&scratch);
}
