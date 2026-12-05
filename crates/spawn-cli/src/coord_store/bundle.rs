//! A mission's context bundle, folded for one task ([`fold`]): the
//! mission's goal and invariants, the decisions in force, the leases its
//! other open tasks hold, and the verified facts its tasks' sealed handoffs
//! established, best first (open tasks' first, then the newest handoffs',
//! then by digest), at most [`MAX_BUNDLE_FACTS`] of them. Written into a
//! contract when it is planned, and folded again when a move of main makes
//! facts it cites stale (the dispatcher's `RefreshFacts` note). It is also
//! where drift reads a task's facts from (`drift::cited_by`), so a drift
//! cites only facts the task's bundle names.
//!
//! A bundle is a record, so its canonical bytes fit `RECORD_CAP`: it is
//! filled within that room ([`Room`]), list by list, each list in the order
//! it keeps its items: the decisions (by digest), then the siblings' leases
//! (from the oldest task), then the facts (best first). A list stops at the
//! first item that would not fit, and a list after one cut short gets
//! nothing, so the lowest-ranked facts go first, then the newest siblings'
//! leases, then decisions. Every item left out is counted ([`Omitted`]),
//! and the full lists stay one `spawn mission` or `spawn context show`
//! away.
//!
//! The store reads each list in pages, in that same order and in one
//! snapshot (`PostgresStore::fold_bundle`): a fold reads no further than it
//! keeps, and one page more, however large the mission grows.
//!
//! The bundle names facts by digest; [`keep`] puts their records in the
//! context store beside the bundle, so `spawn context show <digest>` and a
//! worker's context files can serve each one.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use spawn_core::coord::{
    Canonical, ContextBundle, DecisionRecord, Fact, HandoffPacket, Invariant, RECORD_CAP, Sha256,
    fact_digests,
};
use spawn_core::port::StoreError;
use spawn_postgres::{ContextRecord, PostgresStore};

use super::cas::ContextCas;

/// Most facts a bundle names: 512 digests are about 38 KiB of its canonical
/// bytes, under `RECORD_CAP` (64 KiB) with room for the rest of the bundle.
pub(crate) const MAX_BUNDLE_FACTS: usize = 512;

/// Decisions or sibling leases read per page (a lease is at most about
/// 4 KiB, its path's cap).
const PAGE: usize = 256;

/// Sealed handoffs read per page (each at most `RECORD_CAP`).
const HANDOFF_PAGE: usize = 16;

/// What a bundle leaves out of what the mission holds: facts past
/// [`MAX_BUNDLE_FACTS`] or past `RECORD_CAP`, and siblings' leases and
/// decisions past `RECORD_CAP`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Omitted {
    pub(crate) facts: usize,
    pub(crate) siblings: usize,
    pub(crate) decisions: usize,
}

impl Omitted {
    /// Whether anything was left out.
    pub(crate) const fn any(&self) -> bool {
        self.facts + self.siblings + self.decisions > 0
    }

    /// What was left out, in a few words.
    pub(crate) fn line(&self) -> String {
        format!(
            "{} fact(s), {} sibling lease(s) and {} decision(s) left out",
            self.facts, self.siblings, self.decisions
        )
    }
}

/// A bundle, the facts and the decisions it names by digest, and what it
/// leaves out.
pub(crate) struct Folded {
    pub(crate) bundle: ContextBundle,
    pub(crate) facts: BTreeMap<Sha256, Fact>,
    /// The decisions in force the bundle names, read from the log: [`keep`]
    /// puts them beside it, so a worker reads what its bundle names.
    pub(crate) decisions: BTreeMap<Sha256, DecisionRecord>,
    pub(crate) omitted: Omitted,
}

/// Mission `mission`'s bundle for task `task` (0: one not assigned yet)
/// under `invariants`. It folds the log through its `through_event`: the
/// later of the coordination projections' last event and the newest of the
/// mission's latest sealed handoffs.
pub(crate) fn fold(
    store: &PostgresStore,
    mission: i64,
    task: i64,
    invariants: BTreeSet<Invariant>,
) -> Result<Folded, String> {
    let mut folded = store.fold_bundle(mission, task, |source| {
        let mut bundle = ContextBundle {
            mission,
            through_event: source.through_event,
            goal: Sha256::of(source.mission_text.as_bytes()),
            invariants,
            facts: BTreeSet::new(),
            decisions: BTreeSet::new(),
            siblings: BTreeSet::new(),
        };
        let mut room = Room::left_by(&bundle)?;
        let mut facts = BTreeMap::new();
        let whole = room.fill(
            &mut bundle.decisions,
            pages(PAGE, |at, rows| source.decisions(at, rows)),
            |digest| digest,
        )? == Filled::Whole
            && room.fill(
                &mut bundle.siblings,
                pages(PAGE, |at, rows| source.siblings(at, rows)),
                |sibling| sibling,
            )? == Filled::Whole;
        if whole {
            let ranked = ranked(pages(HANDOFF_PAGE, |at, rows| source.handoffs(at, rows)));
            room.fill(&mut facts, ranked.take(MAX_BUNDLE_FACTS), |(digest, _)| {
                digest
            })?;
        }
        bundle.facts = fact_digests(&facts);
        let totals = source.totals;
        let omitted = Omitted {
            facts: totals.facts.saturating_sub(facts.len()),
            siblings: totals.siblings.saturating_sub(bundle.siblings.len()),
            decisions: totals.decisions.saturating_sub(bundle.decisions.len()),
        };
        Ok(Folded {
            bundle,
            facts,
            decisions: BTreeMap::new(),
            omitted,
        })
    })?;
    // The records of the decisions it names, read after the fold's own
    // snapshot is closed (the fold holds the one connection).
    folded.decisions = decisions_of(store, &folded.bundle.decisions)?;
    Ok(folded)
}

/// The decision records `digests` name, from the control log: what [`keep`]
/// puts in the context store beside the bundle naming them. A digest the
/// log holds as no decision is an error.
fn decisions_of(
    store: &PostgresStore,
    digests: &BTreeSet<Sha256>,
) -> Result<BTreeMap<Sha256, DecisionRecord>, String> {
    let mut decisions = BTreeMap::new();
    for digest in digests {
        let record = store
            .context_record(digest)
            .map_err(|error| format!("read the decision {digest}: {error}"))?
            .ok_or_else(|| format!("the log holds no decision {digest}"))?;
        let ContextRecord::Decision(decision) = record else {
            return Err(format!("{digest} is no decision"));
        };
        decisions.insert(*digest, decision);
    }
    Ok(decisions)
}

/// Whether a list went into a bundle whole, or was cut where its next item
/// would not fit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Filled {
    Whole,
    Cut,
}

/// The bytes a bundle's canonical encoding has left under `RECORD_CAP`.
struct Room(usize);

impl Room {
    /// The room `bundle` leaves with its lists still empty; refused when
    /// that alone is past the cap.
    fn left_by(bundle: &ContextBundle) -> Result<Self, String> {
        let used = bundle
            .encode()
            .map_err(|error| format!("the bundle without its lists: {error}"))?
            .len();
        Ok(Self(RECORD_CAP - used))
    }

    /// Fill the empty `list` from `items`, which come in the order the
    /// bundle keeps them, while each fits: the item's JSON as `shown` puts
    /// it in the bundle, and a comma before all but the list's first.
    /// `Cut` at the first that does not fit; `Whole` when every one went in.
    fn fill<T, S: Serialize + ?Sized>(
        &mut self,
        list: &mut impl Extend<T>,
        items: impl Iterator<Item = Result<T, String>>,
        shown: impl Fn(&T) -> &S,
    ) -> Result<Filled, String> {
        for (held, item) in items.enumerate() {
            let item = item?;
            let bytes = serde_json::to_vec(shown(&item))
                .map_err(|error| format!("a bundle item: {error}"))?
                .len()
                + usize::from(held > 0);
            let Some(left) = self.0.checked_sub(bytes) else {
                return Ok(Filled::Cut);
            };
            self.0 = left;
            list.extend([item]);
        }
        Ok(Filled::Whole)
    }
}

/// Every row `page(offset, limit)` gives, `size` at a time from the first,
/// read only as far as they are taken: a page shorter than `size` is the
/// last.
pub(crate) fn pages<T>(
    size: usize,
    mut page: impl FnMut(usize, usize) -> Result<Vec<T>, StoreError>,
) -> impl Iterator<Item = Result<T, String>> {
    let mut next = Some(0);
    let mut rows = Vec::new().into_iter();
    std::iter::from_fn(move || {
        loop {
            if let Some(row) = rows.next() {
                return Some(Ok(row));
            }
            let offset = next?;
            match page(offset, size) {
                Ok(read) => {
                    next = (read.len() == size).then_some(offset + size);
                    rows = read.into_iter();
                }
                Err(error) => {
                    next = None;
                    return Some(Err(error.to_string()));
                }
            }
        }
    })
}

/// The facts of `handoffs`, which come best first (an open task's before
/// a closed one's, then the newest), each once: a handoff's facts that no
/// handoff before it holds, by digest. A fact ranks by the best handoff
/// that holds it.
fn ranked(
    handoffs: impl Iterator<Item = Result<HandoffPacket, String>>,
) -> impl Iterator<Item = Result<(Sha256, Fact), String>> {
    let mut seen = BTreeSet::new();
    handoffs.flat_map(move |handoff| {
        let fresh = handoff.and_then(|packet| {
            let mut fresh = BTreeMap::new();
            for fact in packet.facts {
                let digest = fact.digest().map_err(|error| error.to_string())?;
                if !seen.contains(&digest) {
                    fresh.insert(digest, fact);
                }
            }
            seen.extend(fresh.keys().copied());
            Ok(fresh)
        });
        let items: Vec<Result<(Sha256, Fact), String>> = match fresh {
            Ok(fresh) => fresh.into_iter().map(Ok).collect(),
            Err(error) => vec![Err(error)],
        };
        items
    })
}

/// Keep `folded`'s bundle, every fact and every decision it names in
/// `cas`; their digests, the bundle's first. Each record is checked
/// against the digest its bundle names: a worker reads what it names, and
/// its task's pin holds them all.
pub(crate) fn keep(cas: &ContextCas, folded: &Folded) -> Result<Vec<Sha256>, String> {
    let mut kept = vec![cas.put(&folded.bundle)?];
    for (digest, fact) in &folded.facts {
        let put = cas.put(fact)?;
        if put != *digest || fact.digest().ok() != Some(put) {
            return Err(format!("the fact {digest} was kept as {put}"));
        }
        kept.push(put);
    }
    for (digest, decision) in &folded.decisions {
        let put = cas.put(decision)?;
        if put != *digest {
            return Err(format!("the decision {digest} was kept as {put}"));
        }
        kept.push(put);
    }
    Ok(kept)
}
