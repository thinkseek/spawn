//! Mission context bundle folding within `RECORD_CAP` and CAS storage (`fold`, `keep`).

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use spawn_core::coord::{
    Canonical, ContextBundle, DecisionRecord, Fact, HandoffPacket, Invariant, RECORD_CAP, Sha256,
    fact_digests,
};
use spawn_core::port::StoreError;
use spawn_postgres::{ContextRecord, PostgresStore};

use super::cas::ContextCas;

pub(crate) const MAX_BUNDLE_FACTS: usize = 512;
const PAGE: usize = 256;
const HANDOFF_PAGE: usize = 16;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Omitted {
    pub(crate) facts: usize,
    pub(crate) siblings: usize,
    pub(crate) decisions: usize,
}

impl Omitted {
    pub(crate) const fn any(&self) -> bool {
        self.facts + self.siblings + self.decisions > 0
    }

    pub(crate) fn line(&self) -> String {
        format!(
            "{} fact(s), {} sibling lease(s) and {} decision(s) left out",
            self.facts, self.siblings, self.decisions
        )
    }
}

pub(crate) struct Folded {
    pub(crate) bundle: ContextBundle,
    pub(crate) facts: BTreeMap<Sha256, Fact>,
    pub(crate) decisions: BTreeMap<Sha256, DecisionRecord>,
    pub(crate) omitted: Omitted,
}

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
            pages(PAGE, |at, n| source.decisions(at, n)),
            |d| d,
        )? == Filled::Whole
            && room.fill(
                &mut bundle.siblings,
                pages(PAGE, |at, n| source.siblings(at, n)),
                |s| s,
            )? == Filled::Whole;
        if whole {
            let ranked = ranked(pages(HANDOFF_PAGE, |at, n| source.handoffs(at, n)));
            room.fill(&mut facts, ranked.take(MAX_BUNDLE_FACTS), |(d, _)| d)?;
        }
        bundle.facts = fact_digests(&facts);
        let totals = source.totals;
        Ok(Folded {
            omitted: Omitted {
                facts: totals.facts.saturating_sub(facts.len()),
                siblings: totals.siblings.saturating_sub(bundle.siblings.len()),
                decisions: totals.decisions.saturating_sub(bundle.decisions.len()),
            },
            bundle,
            facts,
            decisions: BTreeMap::new(),
        })
    })?;
    folded.decisions = decisions_of(store, &folded.bundle.decisions)?;
    Ok(folded)
}

fn decisions_of(
    store: &PostgresStore,
    digests: &BTreeSet<Sha256>,
) -> Result<BTreeMap<Sha256, DecisionRecord>, String> {
    let mut decisions = BTreeMap::new();
    for digest in digests {
        let record = store
            .context_record(digest)
            .map_err(|e| format!("read the decision {digest}: {e}"))?
            .ok_or_else(|| format!("the log holds no decision {digest}"))?;
        let ContextRecord::Decision(decision) = record else {
            return Err(format!("{digest} is no decision"));
        };
        decisions.insert(*digest, decision);
    }
    Ok(decisions)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Filled {
    Whole,
    Cut,
}

struct Room(usize);

impl Room {
    fn left_by(bundle: &ContextBundle) -> Result<Self, StoreError> {
        let used = bundle
            .encode()
            .map_err(|e| StoreError::Rejected(format!("the bundle without its lists: {e}")))?
            .len();
        Ok(Self(RECORD_CAP - used))
    }

    fn fill<T, S: Serialize + ?Sized>(
        &mut self,
        list: &mut impl Extend<T>,
        items: impl Iterator<Item = Result<T, StoreError>>,
        shown: impl Fn(&T) -> &S,
    ) -> Result<Filled, StoreError> {
        for (held, item) in items.enumerate() {
            let item = item?;
            let bytes = serde_json::to_vec(shown(&item))
                .map_err(|e| StoreError::Rejected(format!("a bundle item: {e}")))?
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

pub(crate) fn pages<T>(
    size: usize,
    mut page: impl FnMut(usize, usize) -> Result<Vec<T>, StoreError>,
) -> impl Iterator<Item = Result<T, StoreError>> {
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
                    return Some(Err(error));
                }
            }
        }
    })
}

fn ranked(
    handoffs: impl Iterator<Item = Result<HandoffPacket, StoreError>>,
) -> impl Iterator<Item = Result<(Sha256, Fact), StoreError>> {
    let mut seen = BTreeSet::new();
    handoffs.flat_map(move |handoff| {
        match handoff.and_then(|packet| {
            let mut fresh = BTreeMap::new();
            for fact in packet.facts {
                let digest = fact
                    .digest()
                    .map_err(|e| StoreError::Rejected(e.to_string()))?;
                if !seen.contains(&digest) {
                    fresh.insert(digest, fact);
                }
            }
            seen.extend(fresh.keys().copied());
            Ok(fresh)
        }) {
            Ok(fresh) => fresh.into_iter().map(Ok).collect(),
            Err(error) => vec![Err(error)],
        }
    })
}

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
