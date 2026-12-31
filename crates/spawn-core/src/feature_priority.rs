//! Pure zero-IO capability importance & priority scoring kernel (`55% fatality + 30% heat + 15% blast`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::BuildHasher;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::feature_priority_verified::{
    SpawnFeaturePriorityChainTier, SpawnFeaturePriorityEffectProbe, SpawnFeaturePriorityLiveTruth,
    SpawnFeaturePriorityPriorityBand, spawn_feature_priority_aged_band,
    spawn_feature_priority_aged_gate_job_priority, spawn_feature_priority_band_from_score,
    spawn_feature_priority_cross_repo_effective_fan, spawn_feature_priority_fatality_base,
    spawn_feature_priority_fatality_score, spawn_feature_priority_gate_job_priority,
    spawn_feature_priority_normalize_pct, spawn_feature_priority_queue_rank,
    spawn_feature_priority_unproven_penalty, spawn_feature_priority_weighted_priority_score,
};

fn sat_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn to_u32(value: i64) -> u32 {
    u32::try_from(value.max(0)).unwrap_or(u32::MAX)
}

fn to_cairn_tier(tier: ChainTier) -> SpawnFeaturePriorityChainTier {
    match tier {
        ChainTier::Main => SpawnFeaturePriorityChainTier::Main,
        ChainTier::Core => SpawnFeaturePriorityChainTier::Core,
        ChainTier::Support => SpawnFeaturePriorityChainTier::Support,
    }
}

fn to_cairn_band(band: PriorityBand) -> SpawnFeaturePriorityPriorityBand {
    match band {
        PriorityBand::P0 => SpawnFeaturePriorityPriorityBand::P0,
        PriorityBand::P1 => SpawnFeaturePriorityPriorityBand::P1,
        PriorityBand::P2 => SpawnFeaturePriorityPriorityBand::P2,
    }
}

fn from_cairn_band(band: SpawnFeaturePriorityPriorityBand) -> PriorityBand {
    match band {
        SpawnFeaturePriorityPriorityBand::P0 => PriorityBand::P0,
        SpawnFeaturePriorityPriorityBand::P1 => PriorityBand::P1,
        SpawnFeaturePriorityPriorityBand::P2 => PriorityBand::P2,
    }
}

fn to_cairn_effect(state: EffectProbeState) -> SpawnFeaturePriorityEffectProbe {
    match state {
        EffectProbeState::NotDeclared {} => SpawnFeaturePriorityEffectProbe::NotDeclared,
        EffectProbeState::Active {} => SpawnFeaturePriorityEffectProbe::Active,
        EffectProbeState::Parked {} => SpawnFeaturePriorityEffectProbe::Parked,
    }
}

/// Continuous queue wait threshold (`30 min`) per anti-starvation priority promotion step.
pub const AGING_STEP_MS: i64 = 30 * 60 * 1_000;

/// Criticality chain tier declared in `registry.json` (SSOT).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ChainTier {
    /// Core execution & durability spine (`85`).
    Main,
    /// Primary platform runtime & API (`60`).
    Core,
    /// Supporting surfaces (`30`).
    #[default]
    Support,
}

impl ChainTier {
    /// Canonical chain rollup key (`"main_chain"`, `"core_chain"`, `"support_chain"`).
    #[must_use]
    pub const fn chain_name(self) -> &'static str {
        match self {
            Self::Main => "main_chain",
            Self::Core => "core_chain",
            Self::Support => "support_chain",
        }
    }
    /// Base fatality score (`0..=100`).
    #[must_use]
    pub fn fatality_base(self) -> u32 {
        to_u32(spawn_feature_priority_fatality_base(to_cairn_tier(self)))
    }
    /// Parse a registry tier string.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "main" | "main_chain" => Some(Self::Main),
            "core" | "core_chain" => Some(Self::Core),
            "support" | "support_chain" => Some(Self::Support),
            _ => None,
        }
    }
}

/// Closed priority band (`P0 >= 75`, `P1 = 50..=74`, `P2 = 0..=49`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum PriorityBand {
    /// Highest urgency (`>= 75`).
    P0,
    /// High priority (`50..=74`).
    P1,
    /// Normal priority (`0..=49`).
    P2,
}

impl PriorityBand {
    /// Derive priority band from `0..=100` score.
    #[must_use]
    pub fn from_score(score: u32) -> Self {
        from_cairn_band(spawn_feature_priority_band_from_score(i64::from(score)))
    }
    /// Canonical label (`"P0"`, `"P1"`, `"P2"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::P0 => "P0",
            Self::P1 => "P1",
            Self::P2 => "P2",
        }
    }
    /// Remote gate job priority weight (strictly below `OWNER_PRIORITY = 10`).
    #[must_use]
    pub fn gate_job_priority(self, is_main_green_repair: bool) -> i32 {
        i32::try_from(spawn_feature_priority_gate_job_priority(
            to_cairn_band(self),
            is_main_green_repair,
        ))
        .unwrap_or(0)
    }
    /// Local gate queue sort rank (lower runs first).
    #[must_use]
    pub fn queue_rank(self) -> u8 {
        u8::try_from(spawn_feature_priority_queue_rank(to_cairn_band(self))).unwrap_or(2)
    }
    /// Anti-starvation aged band: promote 1 tier per 30 min waiting (capped at `P0`).
    #[must_use]
    pub fn aged(self, wait_ms: i64) -> Self {
        from_cairn_band(spawn_feature_priority_aged_band(
            to_cairn_band(self),
            wait_ms,
        ))
    }
    /// Remote gate priority weight with anti-starvation aging (never preempts red-main repair `8`).
    #[must_use]
    pub fn aged_gate_job_priority(self, is_main_green_repair: bool, wait_ms: i64) -> i32 {
        i32::try_from(spawn_feature_priority_aged_gate_job_priority(
            to_cairn_band(self),
            is_main_green_repair,
            wait_ms,
        ))
        .unwrap_or(0)
    }
}

/// Pure deterministic `A3` WSJF + 30m anti-starvation sort key (smaller tuple runs first).
#[must_use]
pub fn wsjf_priority_key(score: u32, wait_ms: i64, est_effort_min: u32) -> (u8, u32) {
    let eff_band = PriorityBand::from_score(score).aged(wait_ms);
    let eff_min = u64::from(est_effort_min.max(1));
    let denom = (eff_min * 10_000).isqrt().max(1);
    let wsjf_x100 = (u64::from(score) * 10_000) / denom;
    let clamped = u32::try_from(wsjf_x100).unwrap_or(u32::MAX);
    (eff_band.queue_rank(), u32::MAX - clamped)
}

/// Closed effect-probe declaration posture for priority scoring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EffectProbeState {
    /// No effect probe declared (legacy default).
    NotDeclared {},
    /// Active production-effect probe declared; verified-but-not-live triggers effect-gap boost.
    Active {},
    /// Explicitly parked until an upstream consumer is ready (capped in `P2`, zero idle churn).
    Parked {},
}

impl Default for EffectProbeState {
    fn default() -> Self {
        Self::NotDeclared {}
    }
}

/// Capability record fed into [`score_capabilities`].
pub struct CapabilityInput<'a> {
    /// Capability id.
    pub id: &'a str,
    /// Parent domain id.
    pub domain: &'a str,
    /// Declared chain tier.
    pub chain_tier: ChainTier,
    /// Offline fallback when live single-truth is absent.
    pub has_verification_spec: bool,
    /// Production effect-probe posture (`NotDeclared`, `Active`, `Parked`).
    pub effect_state: EffectProbeState,
    /// Owned repo-relative paths.
    pub files: &'a [String],
    /// Declared tags.
    pub tags: &'a [String],
    /// Incoming static relation count.
    pub fan_in: usize,
}

/// Optional live signals from single-truth evaluation and PG friction history.
#[derive(Default)]
pub struct LiveSignals<'a> {
    /// Live `single_truth.kind` per capability.
    pub truth_kinds: HashMap<&'a str, &'a str>,
    /// Recent system-friction count per capability.
    pub friction_hits: HashMap<String, usize>,
}

/// Deduplicated Git commit history over non-doc code files.
#[derive(Debug, Clone, Default)]
pub struct GitChurn {
    /// Commit sequence numbers touching each code file.
    pub file_commits: HashMap<String, Vec<u32>>,
}

impl GitChurn {
    /// Parse `git log --name-only --pretty=format:COMMIT:%H` output.
    #[must_use]
    pub fn from_git_log_output(stdout: &str) -> Self {
        let (mut churn, mut cid, mut seen) = (Self::default(), 0u32, BTreeSet::new());
        for line in stdout.lines().map(str::trim).filter(|s| !s.is_empty()) {
            if line.starts_with("COMMIT:") {
                cid = cid.saturating_add(1);
                seen.clear();
            } else if cid > 0 && is_code_hotspot(line) && seen.insert(line) {
                churn.file_commits.entry(line.into()).or_default().push(cid);
            }
        }
        churn
    }
    /// Top `limit` code-file hotspots sorted by descending commit count.
    #[must_use]
    pub fn top_hotspots(&self, limit: usize) -> Vec<HotspotRow> {
        let mut rows: Vec<_> = self
            .file_commits
            .iter()
            .filter(|(p, _)| is_code_hotspot(p))
            .map(|(path, c)| HotspotRow {
                path: path.clone(),
                commits: c.len(),
            })
            .collect();
        rows.sort_by(|a, b| b.commits.cmp(&a.commits).then_with(|| a.path.cmp(&b.path)));
        rows.truncate(limit);
        rows
    }
}

/// One ranked code-file hotspot entry.
#[derive(Debug, Clone, Serialize)]
pub struct HotspotRow {
    /// Repo-relative path.
    pub path: String,
    /// Unique commits touching this file.
    pub commits: usize,
}

/// Priority breakdown for one capability.
#[derive(Debug, Clone, Serialize)]
pub struct CapabilityPriority {
    /// Capability id.
    pub id: String,
    /// Parent domain id.
    pub domain: String,
    /// Declared chain tier.
    pub chain: ChainTier,
    /// Declared production effect-probe posture.
    pub effect_state: EffectProbeState,
    /// True when no unproven penalty applied.
    pub verified: bool,
    /// True when owning cross-repo wire/protocol surfaces.
    pub cross_repo: bool,
    /// Static incoming dependency count.
    pub fan_in: usize,
    /// Rounded deduplicated code commits.
    pub churn_commits: usize,
    /// Recent friction incident count.
    pub friction_hits: usize,
    /// Unproven fatality penalty (`0` or `15`).
    pub unproven_penalty: u32,
    /// Normalized heat (`0..=100`).
    pub heat_score: u32,
    /// Normalized blast (`0..=100`).
    pub blast_score: u32,
    /// Combined fatality (`0..=100`).
    pub fatality_score: u32,
    /// Weighted total priority (`0..=100`).
    pub priority_score: u32,
    /// Closed band (`P0`/`P1`/`P2`).
    pub band: PriorityBand,
}

/// Per-chain aggregate rollup.
#[derive(Debug, Clone, Serialize)]
pub struct ChainRollup {
    /// Chain key (`main_chain`, `core_chain`, `support_chain`).
    pub chain: &'static str,
    /// Closed tier enum.
    pub tier: ChainTier,
    /// Capability count.
    pub capabilities: usize,
    /// `P0` count.
    pub p0_count: usize,
    /// `P1` count.
    pub p1_count: usize,
    /// `P2` count.
    pub p2_count: usize,
    /// Sum of deduplicated code commits.
    pub total_churn: usize,
    /// Mean priority score.
    pub avg_priority: u32,
}

/// Full priority ranking report.
#[derive(Debug, Clone, Serialize)]
pub struct PriorityReport {
    /// Chain rollups.
    pub chains: Vec<ChainRollup>,
    /// Ranked capabilities.
    pub capabilities: Vec<CapabilityPriority>,
    /// Top code-file hotspots.
    pub top_hotspots: Vec<HotspotRow>,
}

/// Return `true` for logic/code files and `false` for docs/lockfile metadata.
#[must_use]
pub fn is_code_hotspot(path: &str) -> bool {
    let p = path.trim_start_matches("./");
    if p.is_empty()
        || p.starts_with("docs/")
        || matches!(
            p,
            "Cargo.lock" | "pnpm-lock.yaml" | "web/pnpm-lock.yaml" | "package-lock.json"
        )
    {
        return false;
    }
    !p.rsplit('.')
        .next()
        .filter(|_| p.contains('.'))
        .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("txt"))
}

fn has_cross_repo_surface(files: &[String], tags: &[String]) -> bool {
    tags.iter().any(|t| {
        matches!(
            t.as_str(),
            "cross-repo" | "wire-protocol" | "protocol" | "cairn"
        )
    }) || files.iter().map(|s| s.trim_start_matches("./")).any(|p| {
        p.starts_with("crates/spawn-node-proto/")
            || p.starts_with("spec/cairn/")
            || p == "docs/node-protocol-v1.md"
    })
}

fn unproven_penalty_for(cap: &CapabilityInput<'_>, signals: &LiveSignals<'_>) -> u32 {
    let live_truth = match signals.truth_kinds.get(cap.id).copied() {
        Some("live") => SpawnFeaturePriorityLiveTruth::Live,
        Some("verified") => SpawnFeaturePriorityLiveTruth::Verified,
        Some(_) => SpawnFeaturePriorityLiveTruth::Other,
        None => SpawnFeaturePriorityLiveTruth::Absent,
    };
    to_u32(spawn_feature_priority_unproven_penalty(
        to_cairn_effect(cap.effect_state),
        live_truth,
        cap.has_verification_spec,
    ))
}

fn owner_counts<'a>(inputs: &[CapabilityInput<'a>]) -> HashMap<&'a str, usize> {
    let mut owners: HashMap<&'a str, usize> = HashMap::new();
    for cap in inputs {
        for p in cap
            .files
            .iter()
            .map(|s| s.trim_start_matches("./"))
            .filter(|p| is_code_hotspot(p))
        {
            *owners.entry(p).or_insert(0) += 1;
        }
    }
    owners
}

/// Score capabilities from inputs, deduplicated code churn, and live signals.
#[must_use]
pub fn score_capabilities(
    inputs: &[CapabilityInput<'_>],
    churn: &GitChurn,
    signals: &LiveSignals<'_>,
) -> PriorityReport {
    let owners = owner_counts(inputs);
    let raw: Vec<_> = inputs
        .iter()
        .enumerate()
        .map(|(idx, cap)| {
            let mut credit: HashMap<u32, u64> = HashMap::new();
            for p in cap
                .files
                .iter()
                .map(|s| s.trim_start_matches("./"))
                .filter(|p| is_code_hotspot(p))
            {
                let share = (100 / owners.get(p).copied().unwrap_or(1).max(1) as u64).max(1);
                for &cid in churn.file_commits.get(p).into_iter().flatten() {
                    let e = credit.entry(cid).or_insert(0);
                    *e = (*e).max(share);
                }
            }
            let cross = has_cross_repo_surface(cap.files, cap.tags);
            let eff_fan = usize::try_from(spawn_feature_priority_cross_repo_effective_fan(
                sat_i64(cap.fan_in as u64),
                cross,
            ))
            .unwrap_or(usize::MAX);
            let friction = signals.friction_hits.get(cap.id).copied().unwrap_or(0);
            let unproven = unproven_penalty_for(cap, signals);
            (
                idx,
                credit.values().copied().sum::<u64>(),
                eff_fan,
                cross,
                friction,
                unproven,
            )
        })
        .collect();
    let max_centi = raw.iter().map(|r| r.1).max().unwrap_or(1).max(1);
    let max_fan = raw.iter().map(|r| r.2).max().unwrap_or(1).max(1);
    let mut caps: Vec<_> = raw
        .into_iter()
        .map(
            |(idx, centi, eff_fan, cross_repo, friction_hits, unproven_penalty)| {
                let cap = &inputs[idx];
                let churn_commits = if centi == 0 {
                    0
                } else {
                    usize::try_from((centi + 50) / 100)
                        .unwrap_or(usize::MAX)
                        .max(1)
                };
                let heat_score = to_u32(spawn_feature_priority_normalize_pct(
                    sat_i64(centi),
                    sat_i64(max_centi),
                ));
                let blast_score = to_u32(spawn_feature_priority_normalize_pct(
                    sat_i64(eff_fan as u64),
                    sat_i64(max_fan as u64),
                ));
                let fatality_score = to_u32(spawn_feature_priority_fatality_score(
                    to_cairn_tier(cap.chain_tier),
                    i64::from(unproven_penalty),
                    sat_i64(friction_hits as u64),
                ));
                let priority_score = to_u32(spawn_feature_priority_weighted_priority_score(
                    i64::from(fatality_score),
                    i64::from(heat_score),
                    i64::from(blast_score),
                    to_cairn_effect(cap.effect_state),
                ));
                CapabilityPriority {
                    id: cap.id.into(),
                    domain: cap.domain.into(),
                    chain: cap.chain_tier,
                    effect_state: cap.effect_state,
                    verified: unproven_penalty == 0,
                    cross_repo,
                    fan_in: cap.fan_in,
                    churn_commits,
                    friction_hits,
                    unproven_penalty,
                    heat_score,
                    blast_score,
                    fatality_score,
                    priority_score,
                    band: PriorityBand::from_score(priority_score),
                }
            },
        )
        .collect();
    caps.sort_by(|a, b| {
        b.priority_score
            .cmp(&a.priority_score)
            .then_with(|| b.heat_score.cmp(&a.heat_score))
            .then_with(|| a.id.cmp(&b.id))
    });
    PriorityReport {
        chains: chain_rollups(&caps),
        capabilities: caps,
        top_hotspots: churn.top_hotspots(12),
    }
}

/// Score capabilities directly from a parsed `registry.json` value.
#[must_use]
pub fn compute_priority(
    registry: &Value,
    churn: &GitChurn,
    signals: &LiveSignals<'_>,
) -> PriorityReport {
    let feats = registry["features"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let mut fan_in: HashMap<&str, usize> = HashMap::new();
    for rel in feats
        .iter()
        .flat_map(|f| f["relations"].as_array().into_iter().flatten())
    {
        if matches!(
            rel["kind"].as_str(),
            Some("depends_on" | "uses" | "verified_by" | "implements" | "extends")
        ) && let Some(t) = rel["target"].as_str()
        {
            *fan_in.entry(t).or_insert(0) += 1;
        }
    }
    let owned: Vec<_> = feats
        .iter()
        .filter(|f| f["kind"].as_str() == Some("capability"))
        .filter_map(|f| {
            let id = f["id"].as_str()?;
            let tier = f["chain_tier"]
                .as_str()
                .and_then(ChainTier::parse)
                .unwrap_or(ChainTier::Support);
            let fan = fan_in.get(id).copied().unwrap_or(0);
            let effect_state = match f
                .get("effect_probe")
                .and_then(|v| v.get("kind"))
                .and_then(Value::as_str)
            {
                None => EffectProbeState::NotDeclared {},
                Some("parked_until_consumer") => EffectProbeState::Parked {},
                Some(_) => EffectProbeState::Active {},
            };
            Some((
                id,
                f["parent"].as_str().unwrap_or("unknown"),
                tier,
                f.get("verification").is_some_and(Value::is_object),
                effect_state,
                str_vec(&f["files"]),
                str_vec(&f["tags"]),
                fan,
            ))
        })
        .collect();
    let inputs: Vec<_> = owned
        .iter()
        .map(
            |(id, domain, chain_tier, has_ver, effect_state, files, tags, fan)| CapabilityInput {
                id,
                domain,
                chain_tier: *chain_tier,
                has_verification_spec: *has_ver,
                effect_state: *effect_state,
                files,
                tags,
                fan_in: *fan,
            },
        )
        .collect();
    score_capabilities(&inputs, churn, signals)
}

/// Map a task (via objective's feature or `cap-*` mention in brief) to its highest [`PriorityBand`].
#[must_use]
pub fn task_priority_band<S1: BuildHasher, S2: BuildHasher>(
    task_objective: Option<u32>,
    task_brief: &str,
    objective_features: &HashMap<u32, String, S1>,
    priorities: &HashMap<String, CapabilityPriority, S2>,
) -> PriorityBand {
    let mut best = task_objective
        .and_then(|o| objective_features.get(&o))
        .and_then(|f| priorities.get(f))
        .map_or(PriorityBand::P2, |c| c.band);
    for (id, cap) in priorities {
        if task_brief.contains(id.as_str()) {
            best = best.min(cap.band);
        }
    }
    best
}

fn str_vec(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

fn chain_rollups(caps: &[CapabilityPriority]) -> Vec<ChainRollup> {
    let mut m: BTreeMap<ChainTier, [usize; 6]> = BTreeMap::new();
    for c in caps {
        let e = m.entry(c.chain).or_default();
        e[0] += 1;
        e[1] += usize::from(c.band == PriorityBand::P0);
        e[2] += usize::from(c.band == PriorityBand::P1);
        e[3] += usize::from(c.band == PriorityBand::P2);
        e[4] += c.churn_commits;
        e[5] += c.priority_score as usize;
    }
    [ChainTier::Main, ChainTier::Core, ChainTier::Support]
        .into_iter()
        .filter_map(|tier| {
            let [n, p0, p1, p2, churn, sum] = *m.get(&tier)?;
            Some(ChainRollup {
                chain: tier.chain_name(),
                tier,
                capabilities: n,
                p0_count: p0,
                p1_count: p1,
                p2_count: p2,
                total_churn: churn,
                avg_priority: u32::try_from(sum / n.max(1)).unwrap_or(100),
            })
        })
        .collect()
}
