//! Core feature map records: [`Spec`], [`Relation`], [`Source`], and [`Native`].

use spawn_core::feature_coverage::{EffectProbe, FeatureVerificationSpec};
use spawn_core::feature_priority::ChainTier;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Spec {
    pub(super) id: String,
    pub(super) title: String,
    pub(super) summary: Option<String>,
    pub(super) parent: Option<String>,
    pub(super) kind: String,
    pub(super) tags: Vec<String>,
    pub(super) files: Vec<String>,
    pub(super) relations: Vec<Relation>,
    pub(super) objectives: Vec<u32>,
    pub(super) sources: Vec<Source>,
    pub(super) verification: Option<FeatureVerificationSpec>,
    pub(super) derives_from: Vec<String>,
    pub(super) chain_tier: Option<ChainTier>,
    pub(super) effect_probe: Option<EffectProbe>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Relation {
    pub(super) kind: String,
    pub(super) target: String,
    pub(super) label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Source {
    pub(super) kind: String,
    pub(super) reference: String,
    pub(super) url: Option<String>,
    pub(super) title: Option<String>,
    pub(super) native: Option<Native>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Native {
    Objective { mission: i64, objective: u32 },
    Mission(i64),
    Task(i64),
    Verification { mission: i64, objective: u32 },
    Deploy(i64),
}
