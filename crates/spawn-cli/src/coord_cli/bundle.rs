//! A mission's context bundle, folded for one task ([`fold`]): the
//! mission's goal and invariants, the decisions in force, the leases its
//! other open tasks hold, and the verified facts its tasks' sealed handoffs
//! established, at most [`MAX_BUNDLE_FACTS`] of them ([`ranked_facts`]:
//! open tasks' first, then the newest handoffs', then by digest; how many
//! were left out is counted, never silent). Written into a contract when
//! it is planned, and folded again when a move of main makes facts it
//! cites stale (the dispatcher's `RefreshFacts` note).
//!
//! A bundle is a record, so its canonical bytes fit `RECORD_CAP`
//! ([`fit`]): when the facts, the leases other tasks hold and the
//! decisions in force do not, the lowest-ranked facts go first, then the
//! siblings' leases from the newest task down, then decisions; every one
//! left out is counted ([`Omitted`]), and the full lists stay one
//! `spawn mission` or `spawn context show` away.
//!
//! The bundle names facts by digest; [`keep`] puts their records in the
//! context store beside the bundle, so `spawn context show <digest>` and a
//! worker's context files can serve each one.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use spawn_core::coord::{
    Canonical, ContextBundle, Fact, Invariant, MAGIC, RECORD_CAP, Sha256, Sibling, fact_digests,
};
use spawn_postgres::{MissionHandoff, PostgresStore};

use super::cas::ContextCas;

/// Most facts a bundle names: 512 digests are about 38 KiB of its canonical
/// bytes, well under `RECORD_CAP` (64 KiB) with the rest of the bundle.
pub(crate) const MAX_BUNDLE_FACTS: usize = 512;

/// What a bundle leaves out of what the mission holds: facts past
/// [`MAX_BUNDLE_FACTS`] or past `RECORD_CAP`, and siblings' leases and
/// decisions past `RECORD_CAP` ([`fit`]).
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

/// A bundle, the facts it names by digest, and what it leaves out.
pub(crate) struct Folded {
    pub(crate) bundle: ContextBundle,
    pub(crate) facts: BTreeMap<Sha256, Fact>,
    pub(crate) omitted: Omitted,
}

/// A mission's facts, best first, and how many more there were.
pub(crate) type Ranked = (Vec<(Sha256, Fact)>, usize);

/// The facts of `sources` (each: whether its task is open, its handoff's
/// event id, its facts), each once, at most [`MAX_BUNDLE_FACTS`] of them:
/// a fact ranks by the best handoff that holds it, an open task's before a
/// closed one's, then the newer handoff first, then by digest. Returns them
/// best first and how many were left out.
pub(crate) fn ranked_facts<'a>(
    sources: impl IntoIterator<Item = (bool, i64, &'a [Fact])>,
) -> Result<Ranked, String> {
    let mut best: BTreeMap<Sha256, ((bool, Reverse<i64>), &Fact)> = BTreeMap::new();
    for (open, event, facts) in sources {
        let rank = (!open, Reverse(event));
        for fact in facts {
            let digest = fact.digest().map_err(|error| error.to_string())?;
            let kept = best.entry(digest).or_insert((rank, fact));
            if rank < kept.0 {
                *kept = (rank, fact);
            }
        }
    }
    let mut order: Vec<_> = best
        .into_iter()
        .map(|(digest, (rank, fact))| (rank, digest, fact))
        .collect();
    order.sort_unstable_by_key(|&(rank, digest, _)| (rank, digest));
    let omitted = order.len().saturating_sub(MAX_BUNDLE_FACTS);
    let facts = order
        .into_iter()
        .take(MAX_BUNDLE_FACTS)
        .map(|(_, digest, fact)| (digest, fact.clone()))
        .collect();
    Ok((facts, omitted))
}

/// [`ranked_facts`] of a mission's latest sealed handoffs.
pub(crate) fn bounded_facts(handoffs: &[MissionHandoff]) -> Result<Ranked, String> {
    ranked_facts(
        handoffs
            .iter()
            .map(|handoff| (handoff.open, handoff.event, handoff.packet.facts.as_slice())),
    )
}

/// Mission `mission`'s bundle for task `task` (0: one not assigned yet)
/// under `invariants`. It folds the log through its `through_event`: the
/// later of the coordination projections' last event and the last sealed
/// handoff it takes facts from.
pub(crate) fn fold(
    store: &PostgresStore,
    mission: i64,
    task: i64,
    invariants: BTreeSet<Invariant>,
) -> Result<Folded, String> {
    let inputs = store
        .bundle_inputs(mission, task)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("no mission {mission}"))?;
    let handoffs = store
        .mission_handoffs(mission)
        .map_err(|error| error.to_string())?;
    let through_event = handoffs
        .iter()
        .map(|handoff| handoff.event)
        .fold(inputs.through_event, i64::max);
    let (ranked, beyond) = bounded_facts(&handoffs)?;
    let mut facts: BTreeMap<Sha256, Fact> = ranked.iter().cloned().collect();
    let mut bundle = ContextBundle {
        mission,
        through_event,
        goal: Sha256::of(inputs.mission_text.as_bytes()),
        invariants,
        facts: fact_digests(&facts),
        decisions: inputs.decisions.into_iter().collect(),
        siblings: inputs
            .siblings
            .into_iter()
            .map(|(task, lease)| Sibling { task, lease })
            .collect(),
    };
    let order: Vec<Sha256> = ranked.into_iter().map(|(digest, _)| digest).collect();
    let mut omitted = fit(&mut bundle, order)?;
    omitted.facts += beyond;
    facts.retain(|digest, _| bundle.facts.contains(digest));
    Ok(Folded {
        bundle,
        facts,
        omitted,
    })
}

/// The canonical length of `bundle`: what `Canonical::encode` would write,
/// counted even past `RECORD_CAP`.
fn encoded_len(bundle: &ContextBundle) -> Result<usize, String> {
    serde_json::to_vec(bundle)
        .map(|json| MAGIC.len() + json.len())
        .map_err(|error| format!("the bundle: {error}"))
}

/// The bytes leaving `item` out of a list saves: its JSON and a comma.
fn item_len(item: &impl Serialize) -> Result<usize, String> {
    serde_json::to_vec(item)
        .map(|json| json.len() + 1)
        .map_err(|error| format!("a bundle item: {error}"))
}

/// Trim `bundle` until its canonical bytes fit `RECORD_CAP`: the facts of
/// `ranked` (best first) from the last, then the siblings' leases from the
/// greatest (the newest task's), then the decisions from the greatest
/// digest. What it left out; a bundle that fits is left as it is.
pub(crate) fn fit(bundle: &mut ContextBundle, mut ranked: Vec<Sha256>) -> Result<Omitted, String> {
    let mut omitted = Omitted::default();
    let mut over = encoded_len(bundle)?.saturating_sub(RECORD_CAP);
    while over > 0 {
        let saved = if let Some(digest) = ranked.pop() {
            if !bundle.facts.remove(&digest) {
                continue;
            }
            omitted.facts += 1;
            item_len(&digest)?
        } else if let Some(sibling) = bundle.siblings.pop_last() {
            omitted.siblings += 1;
            item_len(&sibling)?
        } else if let Some(decision) = bundle.decisions.pop_last() {
            omitted.decisions += 1;
            item_len(&decision)?
        } else {
            return Err(format!(
                "the bundle is {over} byte(s) over the record cap with nothing left to leave out"
            ));
        };
        // The estimate counts a comma the last item of a list did not
        // have: measure again once it says the bundle fits.
        over = match over.checked_sub(saved) {
            Some(left) if left > 0 => left,
            _ => encoded_len(bundle)?.saturating_sub(RECORD_CAP),
        };
    }
    Ok(omitted)
}

/// Keep `folded`'s bundle and every fact it names in `cas`; their digests,
/// the bundle's first.
pub(crate) fn keep(cas: &ContextCas, folded: &Folded) -> Result<Vec<Sha256>, String> {
    let mut kept = vec![cas.put(&folded.bundle)?];
    for (digest, fact) in &folded.facts {
        let put = cas.put(fact)?;
        if put != *digest || fact.digest().ok() != Some(put) {
            return Err(format!("the fact {digest} was kept as {put}"));
        }
        kept.push(put);
    }
    Ok(kept)
}
