//! Multi-island 2D MAP-Elites topology with ring migration and lossless checkpointing.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::adversary::CaseVerdict;
use super::{ArchiveInsert, EvolveCandidate, ParetoArchive, analyze_source, jaccard_similarity};

/// Behavioral optimization niche assigned to an evolutionary island.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "niche", rename_all = "snake_case", deny_unknown_fields)]
pub enum IslandNiche {
    /// Headline primary score with moderate tail/simplicity regularization.
    Primary {},
    /// Worst-case tail & adversarial survival before headline mean.
    Robust {},
    /// Concise, low-coupling abstractions to resist overfitting.
    Compact {},
}

impl IslandNiche {
    /// Deterministic round-robin niche assignment for island index `idx`.
    #[must_use]
    pub const fn for_index(idx: usize) -> Self {
        match idx % 3 {
            0 => Self::Primary {},
            1 => Self::Robust {},
            _ => Self::Compact {},
        }
    }
    /// Scalar selection fitness for parent selection and MAP-Elites cell replacement.
    #[must_use]
    pub fn fitness(self, c: &EvolveCandidate) -> f64 {
        match self {
            Self::Primary {} => c.primary + 0.35 * c.tail + 0.08 * c.simplicity,
            Self::Robust {} => c.tail + 0.65 * c.primary + 0.06 * c.simplicity,
            Self::Compact {} => c.primary + 0.30 * c.simplicity + 0.25 * c.tail,
        }
    }
    /// Short label for prompts and telemetry.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Primary {} => "primary",
            Self::Robust {} => "robust",
            Self::Compact {} => "compact",
        }
    }
}

/// Recommend an island count that balances exploration against per-lineage depth.
/// Explicit `requested > 0` is always honored; `0` (`auto`) scales with `budget` so small
/// budgets never starve per-island refinement depth.
#[must_use]
pub const fn recommended_islands(budget: u32, requested: usize) -> usize {
    if requested > 0 {
        requested
    } else if budget <= 9 {
        1
    } else if budget <= 17 {
        2
    } else {
        3
    }
}

/// Map `(tail, simplicity)` into a 4x4 MAP-Elites behavior cell key (`"t{0..3}_s{0..3}"`).
#[must_use]
pub fn behavior_cell_key(tail: f64, simplicity: f64) -> String {
    let bin = |v: f64| -> u8 {
        if !v.is_finite() || v < 25.0 {
            0
        } else if v < 55.0 {
            1
        } else if v < 80.0 {
            2
        } else {
            3
        }
    };
    format!("t{}_s{}", bin(tail), bin(simplicity))
}

/// Lossless serialized candidate snapshot for checkpoint/resume.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateSnapshot {
    /// Candidate metadata and objective scores.
    pub candidate: EvolveCandidate,
    /// Full candidate source code.
    pub code: String,
    /// Diagnostic failure trace retained for reflection.
    pub diag_summary: String,
    /// Optional per-case verdicts for flipped-case counterfactual diffs.
    #[serde(default)]
    pub case_verdicts: Vec<CaseVerdict>,
}

impl CandidateSnapshot {
    /// Rehydrate an [`EvolveCandidate`] with fresh lexical shingles from `code`.
    #[must_use]
    pub fn into_candidate(mut self) -> (EvolveCandidate, Vec<CaseVerdict>) {
        let m = analyze_source(&self.code);
        (
            self.candidate.code,
            self.candidate.diag_summary,
            self.candidate.shingles,
        ) = (self.code, self.diag_summary, m.shingles);
        (self.candidate, self.case_verdicts)
    }
}

/// One isolated evolutionary island combining a Pareto frontier and a 2D MAP-Elites grid.
#[derive(Debug, Clone)]
pub struct IslandState {
    /// Zero-based island identifier.
    pub id: usize,
    /// Optimization niche guiding parent selection and cell replacement.
    pub niche: IslandNiche,
    /// Non-dominated Pareto archive for this island.
    pub archive: ParetoArchive,
    /// 2D behavior grid (`behavior_cell_key` -> cell elite).
    pub grid: BTreeMap<String, EvolveCandidate>,
}

impl IslandState {
    /// Create a fresh island with `niche` and Pareto cap `archive_size`.
    #[must_use]
    pub fn new(id: usize, niche: IslandNiche, archive_size: usize) -> Self {
        Self {
            id,
            niche,
            archive: ParetoArchive::new(archive_size),
            grid: BTreeMap::new(),
        }
    }
    /// Best candidate on this island according to its niche fitness.
    #[must_use]
    pub fn niche_best(&self) -> Option<&EvolveCandidate> {
        self.archive
            .elites()
            .iter()
            .chain(self.grid.values())
            .max_by(|a, b| {
                self.niche
                    .fitness(a)
                    .total_cmp(&self.niche.fitness(b))
                    .then_with(|| a.primary.total_cmp(&b.primary))
            })
    }
    /// Insert `cand` into both the Pareto frontier and the 2D MAP-Elites behavior grid.
    pub fn insert(&mut self, cand: EvolveCandidate) -> ArchiveInsert {
        let key = behavior_cell_key(cand.tail, cand.simplicity);
        let grid_win = self
            .grid
            .get(&key)
            .is_none_or(|cur| self.niche.fitness(&cand) > self.niche.fitness(cur) + 1e-6);
        if grid_win {
            self.grid.insert(key, cand.clone());
        }
        match self.archive.insert(cand) {
            ArchiveInsert::Added {} => ArchiveInsert::Added {},
            ArchiveInsert::Dominated { .. } if grid_win => ArchiveInsert::Added {},
            dom @ ArchiveInsert::Dominated { .. } => dom,
        }
    }
}

/// Multi-island MAP-Elites population with global novelty filtering and ring migration.
#[derive(Debug, Clone)]
pub struct IslandTopology {
    islands: Vec<IslandState>,
    global_shingles: Vec<BTreeSet<String>>,
    verdicts: BTreeMap<u32, Vec<CaseVerdict>>,
    migrations: u32,
}

impl IslandTopology {
    /// Construct `count.max(1)` islands with cycling [`IslandNiche`]s.
    #[must_use]
    pub fn new(count: usize, archive_size: usize) -> Self {
        let islands = (0..count.max(1))
            .map(|id| IslandState::new(id, IslandNiche::for_index(id), archive_size))
            .collect();
        Self {
            islands,
            global_shingles: Vec::new(),
            verdicts: BTreeMap::new(),
            migrations: 0,
        }
    }
    /// All islands in deterministic index order.
    #[must_use]
    pub fn islands(&self) -> &[IslandState] {
        &self.islands
    }
    /// Total ring migrations completed so far.
    #[must_use]
    pub const fn migrations(&self) -> u32 {
        self.migrations
    }
    /// Per-case verdicts stored for candidate `cid`, if recorded.
    #[must_use]
    pub fn verdicts_of(&self, cid: u32) -> &[CaseVerdict] {
        self.verdicts.get(&cid).map_or(&[], Vec::as_slice)
    }
    /// Seed every island with the initial baseline candidate `c0`.
    pub fn seed(&mut self, cand: &EvolveCandidate, verdicts: Vec<CaseVerdict>) {
        self.global_shingles.push(cand.shingles.clone());
        self.verdicts.insert(cand.cid, verdicts);
        for isl in &mut self.islands {
            isl.insert(cand.clone());
        }
    }
    /// Returns `true` if `shingles` meets or exceeds `threshold` Jaccard overlap globally.
    #[must_use]
    pub fn is_global_duplicate(&self, shingles: &BTreeSet<String>, threshold: f64) -> bool {
        self.global_shingles
            .iter()
            .any(|seen| jaccard_similarity(shingles, seen) >= threshold)
    }
    /// Insert an evaluated candidate into island `island_id`.
    pub fn insert(
        &mut self,
        island_id: usize,
        cand: EvolveCandidate,
        verdicts: Vec<CaseVerdict>,
    ) -> ArchiveInsert {
        self.global_shingles.push(cand.shingles.clone());
        self.verdicts.insert(cand.cid, verdicts);
        let idx = island_id % self.islands.len();
        self.islands[idx].insert(cand)
    }
    /// Select a primary niche parent and an optional structurally diverse mate from another behavior cell.
    #[must_use]
    pub fn select_parents(
        &self,
        island_id: usize,
        wave: u32,
    ) -> Option<(EvolveCandidate, Option<EvolveCandidate>)> {
        let isl = &self.islands[island_id % self.islands.len()];
        let primary = isl.niche_best()?.clone();
        let p_cell = behavior_cell_key(primary.tail, primary.simplicity);
        let mut peers: Vec<&EvolveCandidate> = isl
            .grid
            .iter()
            .filter(|(k, c)| **k != p_cell && c.cid != primary.cid && c.cid != 0)
            .map(|(_, c)| c)
            .collect();
        if peers.is_empty() {
            peers = isl
                .archive
                .elites()
                .iter()
                .filter(|c| c.cid != primary.cid && c.cid != 0)
                .collect();
        }
        let mate = (!peers.is_empty()).then(|| peers[(wave as usize) % peers.len()].clone());
        Some((primary, mate))
    }
    /// Copy each island's niche-best elite into the next island in a ring (`i -> (i+1) % n`).
    pub fn migrate_ring(&mut self) -> usize {
        let n = self.islands.len();
        if n < 2 {
            return 0;
        }
        let migrants: Vec<Option<EvolveCandidate>> = self
            .islands
            .iter()
            .map(|i| i.niche_best().cloned())
            .collect();
        let mut moved = 0usize;
        for (i, cand_opt) in migrants.into_iter().enumerate() {
            let Some(cand) = cand_opt else { continue };
            let dst = &mut self.islands[(i + 1) % n];
            let has = dst.archive.elites().iter().any(|e| e.cid == cand.cid)
                || dst.grid.values().any(|e| e.cid == cand.cid);
            if !has && matches!(dst.insert(cand), ArchiveInsert::Added {}) {
                moved += 1;
            }
        }
        if moved > 0 {
            self.migrations += 1;
        }
        moved
    }
    /// Global best candidate across all islands by `(primary, tail, simplicity)`.
    #[must_use]
    pub fn global_champion(&self) -> Option<&EvolveCandidate> {
        self.islands
            .iter()
            .flat_map(|i| i.archive.elites().iter().chain(i.grid.values()))
            .max_by(|a, b| {
                a.primary
                    .total_cmp(&b.primary)
                    .then_with(|| a.tail.total_cmp(&b.tail))
                    .then_with(|| a.simplicity.total_cmp(&b.simplicity))
            })
    }
    /// Total occupied 2D MAP-Elites cells summed across islands.
    #[must_use]
    pub fn occupied_cells(&self) -> usize {
        self.islands.iter().map(|i| i.grid.len()).sum()
    }
    /// Export a lossless per-island checkpoint snapshot list.
    #[must_use]
    pub fn snapshot(&self) -> Vec<(usize, Vec<CandidateSnapshot>)> {
        self.islands
            .iter()
            .map(|isl| {
                let (mut seen, mut snaps) = (BTreeSet::new(), Vec::new());
                for c in isl.archive.elites().iter().chain(isl.grid.values()) {
                    if seen.insert(c.cid) {
                        snaps.push(CandidateSnapshot {
                            candidate: c.clone(),
                            code: c.code.clone(),
                            diag_summary: c.diag_summary.clone(),
                            case_verdicts: self.verdicts_of(c.cid).to_vec(),
                        });
                    }
                }
                (isl.id, snaps)
            })
            .collect()
    }
    /// Restore an [`IslandTopology`] from a checkpoint produced by [`Self::snapshot`].
    #[must_use]
    pub fn from_snapshot(
        count: usize,
        archive_size: usize,
        snaps: Vec<(usize, Vec<CandidateSnapshot>)>,
    ) -> Self {
        let mut topo = Self::new(count, archive_size);
        for (isl_id, items) in snaps {
            for snap in items {
                let (cand, verdicts) = snap.into_candidate();
                topo.insert(isl_id, cand, verdicts);
            }
        }
        topo
    }
}
