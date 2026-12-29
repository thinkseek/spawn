//! Pure feature-map coverage, bidirectional indexing, wild-file ("野文件")

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Current schema version for the feature coverage registry and scan reports.
pub const SCHEMA_VERSION: u32 = 1;

/// One explicit exclusion rule disclosing why a matching path is outside
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExclusionRule {
    /// Stable rule identifier (e.g. `target-build-output`).
    pub id: String,
    /// Repository-relative glob pattern matched against candidate paths.
    pub pattern: String,
    /// Exclusion category label (e.g. `build-artifact`, `generated`).
    pub category: String,
    /// Human-readable rationale for keeping matching paths out of scope.
    pub reason: String,
}

/// Disclosed project file-universe boundary: what categories of files belong
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundaryPolicy {
    /// Repository or project name.
    pub project_name: String,
    /// High-level summary of what belongs inside the feature coverage boundary.
    pub description: String,
    /// Categories of files included in coverage accounting.
    pub included_categories: Vec<String>,
    /// Ordered exclusion rules applied before scoping coverage checks.
    pub exclusions: Vec<ExclusionRule>,
}

const GENERIC_ONLY_EXCLUSIONS: [&str; 2] = ["dist-build-output", "build-output"];

const GENERIC_EXCLUSIONS: &[(&str, &str, &str, &str)] = &[
    (
        "vcs-metadata",
        ".git/**",
        "vcs",
        "Git internal object store and repository metadata are never feature artifacts.",
    ),
    (
        "rust-build-output",
        "target/**",
        "build-cache",
        "Cargo build outputs are derived and rebuildable from source.",
    ),
    (
        "node-dependencies",
        "**/node_modules/**",
        "dependency-cache",
        "Installed third-party frontend packages are external dependencies, not authored project files.",
    ),
    (
        "pnpm-store",
        "**/.pnpm-store/**",
        "dependency-cache",
        "pnpm content-addressable package store is a local dependency cache.",
    ),
    (
        "dist-build-output",
        "dist/**",
        "build-cache",
        "A root `dist/` bundle is derived build output.",
    ),
    (
        "build-output",
        "build/**",
        "build-cache",
        "A root `build/` directory is derived build output.",
    ),
    (
        "secrets-env-dotfile",
        "**/.env",
        "secrets",
        "Environment secret files are never indexed or associated in the feature registry.",
    ),
    (
        "secrets-env-variants",
        "**/.env.*",
        "secrets",
        "Environment secret variants are never indexed or associated in the feature registry.",
    ),
    (
        "secrets-env-suffix",
        "**/*.env",
        "secrets",
        "Host environment files (such as spawn.env) hold secrets and are excluded.",
    ),
    (
        "secrets-private-keys",
        "**/*.key",
        "secrets",
        "Private key material is never indexed in feature coverage.",
    ),
    (
        "secrets-pem-certs",
        "**/*.pem",
        "secrets",
        "PEM key/certificate files are excluded from feature coverage.",
    ),
    (
        "secrets-gpg-encrypted",
        "**/*.gpg",
        "secrets",
        "GPG-encrypted secrets and backup artifacts are excluded from feature coverage.",
    ),
    (
        "secrets-directory",
        "**/secrets/**",
        "secrets",
        "Dedicated secrets directories are never crawled or indexed.",
    ),
    (
        "os-ds-store",
        "**/.DS_Store",
        "editor-temp",
        "macOS Finder metadata files are transient local artifacts.",
    ),
    (
        "editor-swap-files",
        "**/*.swp",
        "editor-temp",
        "Editor swap files are transient local artifacts.",
    ),
    (
        "editor-swo-files",
        "**/*.swo",
        "editor-temp",
        "Secondary editor swap files are transient local artifacts.",
    ),
    (
        "editor-backup-tilde",
        "**/*~",
        "editor-temp",
        "Editor tilde backup files are transient local artifacts.",
    ),
    (
        "rust-backup-files",
        "**/*.rs.bk",
        "editor-temp",
        "Rust formatter backup files (gitignored) are transient local artifacts.",
    ),
    (
        "cargo-lock-backup",
        "Cargo.lock.bak",
        "editor-temp",
        "Transient Cargo.lock backup file (gitignored) is outside project coverage.",
    ),
    (
        "transient-logs",
        "**/*.log",
        "transient",
        "Runtime log files are transient diagnostic outputs.",
    ),
    (
        "transient-tmp",
        "**/*.tmp",
        "transient",
        "Temporary scratch files are outside durable project coverage.",
    ),
    (
        "transient-part",
        "**/*.part",
        "transient",
        "Partial transfer/download files are transient artifacts.",
    ),
    (
        "tool-caches",
        "**/.cache/**",
        "build-cache",
        "Tool caches are derived and rebuildable.",
    ),
    (
        "python-bytecode-cache",
        "**/__pycache__/**",
        "build-cache",
        "Python bytecode caches are derived build artifacts.",
    ),
];

const SPAWN_EXCLUSIONS: &[(&str, &str, &str, &str)] = &[
    (
        "web-build-output",
        "web/dist/**",
        "build-cache",
        "Compiled frontend bundle is derived build output.",
    ),
    (
        "spawn-runtime-state",
        ".spawn/**",
        "runtime-state",
        "Ephemeral agent execution markers and exit files are runtime state, not project deliverables.",
    ),
    (
        "engine-runtime-state",
        ".claude/**",
        "runtime-state",
        "Local coding-engine runtime state and worktrees are excluded from project coverage.",
    ),
    (
        "rsi-gate-owner-state",
        "rsi/.gate-owner/**",
        "runtime-state",
        "Ephemeral RSI gate owner lease and runtime state (gitignored) are not authored project artifacts.",
    ),
    (
        "deployed-controller-marker",
        ".controller",
        "runtime-state",
        "Root deploy marker (the 41-byte commit id written by deploy/controller.sh into a deployed controller tree) is runtime state, not an authored project artifact.",
    ),
];

fn make_exclusions(rows: &[(&str, &str, &str, &str)]) -> Vec<ExclusionRule> {
    rows.iter()
        .map(|&(id, pattern, category, reason)| ExclusionRule {
            id: id.into(),
            pattern: pattern.into(),
            category: category.into(),
            reason: reason.into(),
        })
        .collect()
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).into()).collect()
}

impl BoundaryPolicy {
    /// Default disclosed file-universe boundary usable by any repository.
    pub fn default_generic_boundary(project_name: &str) -> Self {
        Self {
            project_name: project_name.into(),
            description: "All tracked project files inside the repository root, plus any newly created untracked in-scope files. Derived build outputs, VCS internals, third-party installed dependencies, local OS/editor temporary files, and secrets/credentials are explicitly excluded and never counted as covered.".into(),
            included_categories: strings(&[
                "tracked-source", "tests", "docs", "config", "assets",
                "untracked-in-scope-artifacts",
            ]),
            exclusions: make_exclusions(GENERIC_EXCLUSIONS),
        }
    }

    /// Default disclosed project file-universe boundary for the Spawn repository.
    pub fn default_spawn_boundary() -> Self {
        let mut policy = Self::default_generic_boundary("Spawn");
        policy.description = "All tracked project source, tests, docs, configuration, scripts, deploy specs, web assets, and RSI backlogs/scenarios inside the repository root, plus any newly created untracked in-scope files. Derived build caches, VCS internals, third-party installed dependencies, ephemeral agent runtime files, local editor swap files, and secrets/credentials are explicitly excluded and never counted as covered.".into();
        policy.included_categories = strings(&[
            "tracked-source",
            "tests",
            "docs",
            "config",
            "assets",
            "deploy-and-scripts",
            "rsi-scenarios-and-backlogs",
            "untracked-in-scope-artifacts",
        ]);
        policy
            .exclusions
            .retain(|rule| !GENERIC_ONLY_EXCLUSIONS.contains(&rule.id.as_str()));
        let at = policy
            .exclusions
            .iter()
            .position(|rule| rule.id == "pnpm-store")
            .map_or(0, |index| index + 1);
        policy
            .exclusions
            .splice(at..at, make_exclusions(SPAWN_EXCLUSIONS));
        policy
    }
}

/// Kind of feature node in the registry graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FeatureKind {
    /// Top-level functional domain grouping related capabilities.
    Domain,
    /// User- or system-facing capability.
    Capability,
    /// Cohesive delivery initiative spanning capabilities or slices.
    Initiative,
    /// Vertical delivery slice within an initiative or capability.
    Slice,
    /// Research/exploration initiative.
    ResearchInitiative,
    /// Technical subsystem component.
    Subsystem,
}

impl FeatureKind {
    /// Whether this kind is permitted to sit at the top level without a parent
    pub const fn may_be_root(self) -> bool {
        matches!(
            self,
            Self::Domain | Self::Initiative | Self::ResearchInitiative
        )
    }
}

/// Typed directed relation between two feature nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationKind {
    /// Source depends on target at build, data, code, process, or runtime boundary.
    DependsOn,
    /// Source blocks target.
    Blocks,
    /// Source implements target.
    Implements,
    /// Source extends target.
    Extends,
    /// Non-directional informational link to target.
    RelatesTo,
    /// Source supersedes target.
    Supersedes,
    /// Source verifies target (test/gate coverage).
    Verifies,
    /// Source is documented by target.
    DocumentedBy,
    /// Hierarchical containment of target feature node.
    Contains,
}

/// One typed edge from a feature node to another feature node by ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureRelation {
    /// Relation semantic kind.
    pub kind: RelationKind,
    /// Target feature node identifier.
    pub target: String,
    /// Optional clarifying note (e.g. non-code dependency justification).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Closed check specification for a feature node's atomic verification
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FeatureCheck {
    /// A gate scenario must pass.
    Scenario {
        /// Scenario name or stem (e.g. `"check-features"`).
        name: String,
    },
    /// A named gate check must pass.
    Check {
        /// Check identifier (e.g. `"tests"`, `"clippy"`).
        name: String,
    },
    /// A test command must pass.
    Test {
        /// Command executed to verify the feature.
        command: String,
    },
    /// Independent reviewer sign-off is required.
    Review {},
}

fn default_http_ok_status() -> u16 {
    200
}

/// Closed production-effect probe specification attached to a feature node.
/// Connects code verification (`verified`) to observable real-world effect (`live`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EffectProbe {
    /// Live HTTP endpoint health/readiness assertion.
    HttpHealth {
        /// Probe URL (`https://...` or loopback `http://127.0.0.1:...`).
        url: String,
        /// Expected HTTP status code (defaults to `200`).
        #[serde(default = "default_http_ok_status")]
        expect_status: u16,
    },
    /// Resident service expected to stay active on a named host.
    ServiceActive {
        /// Target host identifier (e.g. `n252`, `desktop`, `gcp-edge`).
        host: String,
        /// Systemd or LaunchAgent unit name.
        unit: String,
    },
    /// Library, compiler, or kernel proven by active downstream consumer repositories.
    CrossRepoConsumer {
        /// Consumer repositories/services linking or running this capability.
        consumers: Vec<String>,
    },
    /// External real-world outcome metric (e.g. published works, human sessions).
    ExternalOutcome {
        /// Observable metric key.
        metric: String,
        /// Target criterion for real-world impact.
        target: String,
    },
    /// Explicitly parked until a real upstream consumer is ready (prevents idle churn).
    ParkedUntilConsumer {
        /// Intended consumer repository or runtime.
        consumer: String,
        /// Honest rationale for keeping compute parked.
        reason: String,
    },
}

/// Atomic verification proposition attached to a feature node in the registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureVerificationSpec {
    /// Closed acceptance criterion verifying the feature's behavior.
    pub check: FeatureCheck,
    /// Named coordination invariants enforced on candidate tasks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invariants: Vec<String>,
}

/// Provenance evidence attached to a feature node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureProvenance {
    /// Linked objective identifiers.
    #[serde(default)]
    pub objectives: Vec<String>,
    /// Linked task identifiers.
    #[serde(default)]
    pub tasks: Vec<String>,
    /// Linked agent identifiers.
    #[serde(default)]
    pub agents: Vec<String>,
    /// Linked commit SHAs or references.
    #[serde(default)]
    pub commits: Vec<String>,
    /// Linked test files or scenario names.
    #[serde(default)]
    pub tests: Vec<String>,
    /// Linked deployment unit or rollout references.
    #[serde(default)]
    pub deploys: Vec<String>,
    /// Linked artifact identifiers or paths.
    #[serde(default)]
    pub artifacts: Vec<String>,
    /// Linked design discussion or issue references.
    #[serde(default)]
    pub discussions: Vec<String>,
    #[serde(skip)]
    pub(crate) verification: Option<FeatureVerificationSpec>,
    #[serde(skip)]
    pub(crate) derives_from: Vec<String>,
    #[serde(skip)]
    pub(crate) effect_probe: Option<EffectProbe>,
}

/// One genuine feature node in the project feature map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureNode {
    /// Unique kebab-case feature identifier.
    pub id: String,
    /// Human-readable display title.
    pub title: String,
    /// Architectural kind of this node.
    pub kind: FeatureKind,
    /// Optional parent feature ID forming the containment hierarchy.
    pub parent: Option<String>,
    /// Concise summary of the feature's responsibility.
    pub summary: String,
    /// Optional status note recorded for operators.
    pub status_note: Option<String>,
    /// Repository-relative paths or globs owned by this feature.
    pub files: Vec<String>,
    /// Directed typed relations from this node to other feature nodes.
    pub relations: Vec<FeatureRelation>,
    /// Provenance metadata supporting this node (also holds hoisted `verification`).
    pub provenance: FeatureProvenance,
}

impl FeatureNode {
    /// Optional atomic verification specification declared on this feature node.
    pub const fn verification(&self) -> Option<&FeatureVerificationSpec> {
        self.provenance.verification.as_ref()
    }

    /// Root intent clause ids this feature derives from (Rule ①).
    pub fn derives_from(&self) -> &[String] {
        &self.provenance.derives_from
    }

    /// Optional production-effect probe declared on this feature node.
    pub const fn effect_probe(&self) -> Option<&EffectProbe> {
        self.provenance.effect_probe.as_ref()
    }
}

#[derive(Serialize)]
struct FeatureNodeRefWire<'a> {
    id: &'a str,
    title: &'a str,
    kind: FeatureKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent: Option<&'a str>,
    summary: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    status_note: Option<&'a str>,
    files: &'a [String],
    relations: &'a [FeatureRelation],
    provenance: &'a FeatureProvenance,
    #[serde(skip_serializing_if = "Option::is_none")]
    verification: Option<&'a FeatureVerificationSpec>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    derives_from: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    effect_probe: Option<&'a EffectProbe>,
}

#[derive(Deserialize)]
struct FeatureNodeOwnedWire {
    id: String,
    title: String,
    kind: FeatureKind,
    #[serde(default)]
    parent: Option<String>,
    summary: String,
    #[serde(default)]
    status_note: Option<String>,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    relations: Vec<FeatureRelation>,
    #[serde(default)]
    provenance: FeatureProvenance,
    #[serde(default)]
    verification: Option<FeatureVerificationSpec>,
    #[serde(default)]
    derives_from: Vec<String>,
    #[serde(default)]
    effect_probe: Option<EffectProbe>,
}

impl Serialize for FeatureNode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        FeatureNodeRefWire {
            id: &self.id,
            title: &self.title,
            kind: self.kind,
            parent: self.parent.as_deref(),
            summary: &self.summary,
            status_note: self.status_note.as_deref(),
            files: &self.files,
            relations: &self.relations,
            provenance: &self.provenance,
            verification: self.provenance.verification.as_ref(),
            derives_from: &self.provenance.derives_from,
            effect_probe: self.provenance.effect_probe.as_ref(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FeatureNode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut wire = FeatureNodeOwnedWire::deserialize(deserializer)?;
        wire.provenance.verification = wire.verification;
        wire.provenance.derives_from = wire.derives_from;
        wire.provenance.effect_probe = wire.effect_probe;
        Ok(Self {
            id: wire.id,
            title: wire.title,
            kind: wire.kind,
            parent: wire.parent,
            summary: wire.summary,
            status_note: wire.status_note,
            files: wire.files,
            relations: wire.relations,
            provenance: wire.provenance,
        })
    }
}

/// Versioned, JSON-serializable project feature-map registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureRegistry {
    /// Registry schema format version (currently [`SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Initiative identifier owning this registry.
    pub initiative_id: String,
    /// Explicit inclusion/exclusion boundary policy.
    pub boundary: BoundaryPolicy,
    /// Registered feature nodes.
    pub features: Vec<FeatureNode>,
    /// Closed root intent clauses every capability must derive from (Rule ①).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intent: Vec<IntentClause>,
}

/// One closed root intent clause anchoring the feature map (Rule ①).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentClause {
    /// Stable clause identifier referenced by features' `derives_from`.
    pub id: String,
    /// Normative statement of the intent.
    pub statement: String,
    /// Illustrative examples satisfying the intent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub examples: Vec<String>,
    /// Illustrative counterexamples violating the intent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub counterexamples: Vec<String>,
}

/// Rule ① root-intent continuity problems: with no declared `intent`, only
pub fn intent_problems(registry: &FeatureRegistry) -> Vec<String> {
    let mut problems = Vec::new();
    if registry.intent.is_empty() {
        for feature in registry
            .features
            .iter()
            .filter(|f| !f.derives_from().is_empty())
        {
            problems.push(format!(
                "feature `{}` sets `derives_from` but registry declares no `intent`",
                feature.id
            ));
        }
        return problems;
    }
    let mut declared = BTreeSet::new();
    for clause in &registry.intent {
        if clause.id.trim().is_empty() || clause.statement.trim().is_empty() {
            problems.push(format!(
                "intent clause `{}` needs a non-empty id and statement",
                clause.id
            ));
        }
        if !declared.insert(clause.id.as_str()) {
            problems.push(format!(
                "intent clause `{}` is declared more than once",
                clause.id
            ));
        }
    }
    let mut covered = BTreeSet::new();
    for feature in &registry.features {
        if feature.derives_from().is_empty() && !feature.kind.may_be_root() {
            problems.push(format!(
                "feature `{}` is orphaned: no `derives_from` intent",
                feature.id
            ));
        }
        for id in feature.derives_from() {
            if declared.contains(id.as_str()) {
                covered.insert(id.as_str());
            } else {
                problems.push(format!(
                    "feature `{}` derives from undeclared intent `{id}`",
                    feature.id
                ));
            }
        }
    }
    for id in declared.difference(&covered) {
        problems.push(format!(
            "intent clause `{id}` is not derived by any feature"
        ));
    }
    problems
}

/// One file observed by the IO adapter inside the project root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventoryEntry {
    /// Repository-relative Unix path.
    pub path: String,
    /// Whether the file is tracked in version control.
    pub tracked: bool,
    /// File size in bytes.
    pub size_bytes: u64,
    /// Optional hex SHA-256 content digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// Strictly separated coverage and consistency metrics from a scan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanCounts {
    /// Total inventory entries examined before exclusions.
    pub total_seen: usize,
    /// Non-excluded files subject to feature coverage requirements.
    pub in_scope: usize,
    /// In-scope files associated with at least one feature node.
    pub covered: usize,
    /// In-scope files with zero feature associations.
    pub unassociated_wild: usize,
    /// File references in the registry that no longer exist in inventory.
    pub stale_references: usize,
    /// Inventory files matched by explicit [`BoundaryPolicy`] exclusions.
    pub explicit_exclusions: usize,
    /// In-scope files associated with two or more feature nodes.
    pub multi_feature_files: usize,
    /// Non-root feature nodes lacking a parent or incoming `contains` relation.
    pub orphan_features: usize,
    /// Structural consistency errors (dangling links, self-links, cycles, duplicates, invalid paths).
    pub invalid_relations: usize,
}

/// One in-scope existing file with zero feature associations ("野文件").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WildFileFinding {
    /// Repository-relative path of the unassociated file.
    pub path: String,
    /// Whether the file is tracked in Git.
    pub tracked: bool,
    /// File size in bytes.
    pub size_bytes: u64,
    /// Explanation of why the file was flagged.
    pub reason: String,
    /// Diagnostic clues supporting association or investigation.
    pub evidence: Vec<String>,
    /// Candidate feature IDs heuristically suggested for attachment.
    pub suggested_features: Vec<String>,
}

/// One feature-map file link pointing to a file that does not exist in the
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleFileReference {
    /// Missing repository-relative file path referenced by a feature.
    pub path: String,
    /// Feature IDs still listing `path`.
    pub referencing_features: Vec<String>,
    /// Existing inventory paths suggested as likely rename targets.
    pub rename_candidates: Vec<String>,
}

/// One file or directory matched by an explicit exclusion rule. Reported
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedFileEntry {
    /// Excluded repository-relative path.
    pub path: String,
    /// Identifier of the matching [`ExclusionRule`].
    pub rule_id: String,
    /// Category inherited from the matching exclusion rule.
    pub category: String,
    /// Reason inherited from the matching exclusion rule.
    pub reason: String,
}

/// Bidirectional many-to-many index between genuine features and in-scope files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BidirectionalIndex {
    /// Mapping from feature ID to sorted associated file paths.
    pub feature_to_files: BTreeMap<String, Vec<String>>,
    /// Mapping from in-scope file path to sorted owning feature IDs.
    pub file_to_features: BTreeMap<String, Vec<String>>,
}

/// Graph and path consistency findings over a [`FeatureRegistry`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsistencyReport {
    /// Feature IDs missing required parent/containment links.
    pub orphan_features: Vec<String>,
    /// Relations pointing to unknown target feature IDs or parents.
    pub dangling_relations: Vec<String>,
    /// Features whose parent or relation points to themselves.
    pub self_links: Vec<String>,
    /// Formatted descriptions of detected hierarchy or dependency cycles.
    pub cycle_errors: Vec<String>,
    /// Feature IDs appearing more than once in the registry.
    pub duplicate_feature_ids: Vec<String>,
    /// Registry file patterns failing path normalization checks.
    pub invalid_paths: Vec<String>,
}

impl ConsistencyReport {
    /// True when the registry graph has no structural or path errors.
    pub fn is_clean(&self) -> bool {
        self.orphan_features.is_empty()
            && self.dangling_relations.is_empty()
            && self.self_links.is_empty()
            && self.cycle_errors.is_empty()
            && self.duplicate_feature_ids.is_empty()
            && self.invalid_paths.is_empty()
    }
}

/// Complete result of a one-click unassociated-file and consistency scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanReport {
    /// Schema format version of the scan report.
    pub schema_version: u32,
    /// Scan timestamp in Unix epoch milliseconds.
    pub scanned_at_ms: i64,
    /// Initiative identifier from the scanned registry.
    pub initiative_id: String,
    /// Boundary policy applied during scanning.
    pub boundary: BoundaryPolicy,
    /// Aggregate coverage and consistency counters.
    pub counts: ScanCounts,
    /// In-scope files lacking any feature association.
    pub unassociated_files: Vec<WildFileFinding>,
    /// Stale paths referenced by features but absent from inventory.
    pub stale_references: Vec<StaleFileReference>,
    /// Inventory paths excluded by explicit boundary rules.
    pub excluded_files: Vec<ExcludedFileEntry>,
    /// Computed bidirectional index between features and in-scope files.
    pub bidirectional_index: BidirectionalIndex,
    /// Graph and path consistency report.
    pub consistency: ConsistencyReport,
}

impl ScanReport {
    /// True when every in-scope file is associated, no references are stale,
    pub fn is_clean(&self) -> bool {
        self.unassociated_files.is_empty()
            && self.stale_references.is_empty()
            && self.consistency.is_clean()
    }
}

/// Summary returned after associating an in-scope file with one or more
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssociationUpdate {
    /// Normalized file path targeted by the association update.
    pub path: String,
    /// Feature IDs newly linked to `path`.
    pub added_to_features: Vec<String>,
    /// Feature IDs that already owned `path`.
    pub already_associated_features: Vec<String>,
    /// Complete sorted list of features now referencing `path`.
    pub all_associated_features: Vec<String>,
}

/// True when `raw` is already a valid canonical repository-relative path whose
/// normalized form is identical to `raw`. This mirrors the acceptance checks of
/// [`normalize_repo_path`] without allocating or producing error text.
fn is_canonical_relative(raw: &str) -> bool {
    if raw.is_empty()
        || raw.contains('\\')
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.chars().any(char::is_control)
    {
        return false;
    }
    let bytes = raw.as_bytes();
    if bytes.get(1) == Some(&b':') && bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        return false;
    }
    raw.split('/')
        .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// Normalize and validate a repository-relative file path.
pub fn normalize_repo_path(raw: &str) -> Result<String, String> {
    // Fast path for the overwhelmingly common already-canonical path: no
    // backslashes, no control bytes, no drive/trailing-slash/empty/dot
    // segments. The normalized form is exactly `raw`, so a single allocation
    // replaces the replace + split + join triple. The slow path below keeps
    // the precise legacy error messages for every rejected/rewritten input.
    if is_canonical_relative(raw) {
        return Ok(raw.to_string());
    }
    if raw.is_empty() {
        return Err("path must not be empty".to_string());
    }
    if raw.chars().any(char::is_control) {
        return Err(format!("path {raw:?} contains a control character"));
    }
    let replaced = raw.replace('\\', "/");
    if replaced.starts_with('/') {
        return Err(format!(
            "path {raw:?} must be repository-relative, not absolute"
        ));
    }
    if replaced.ends_with('/') {
        return Err(format!(
            "path {raw:?} must name a file, not a trailing slash"
        ));
    }
    if replaced.as_bytes().get(1) == Some(&b':')
        && replaced
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
    {
        return Err(format!("path {raw:?} must not contain a drive prefix"));
    }
    let mut parts = Vec::new();
    for segment in replaced.split('/') {
        if segment.is_empty() {
            return Err(format!("path {raw:?} contains an empty path segment"));
        }
        if segment == "." || segment == ".." {
            return Err(format!(
                "path {raw:?} contains traversal segment {segment:?}"
            ));
        }
        parts.push(segment);
    }
    Ok(parts.join("/"))
}

fn normalize_inventory_path(raw: &str) -> Result<(String, bool), String> {
    if let Some(trimmed) = raw.strip_suffix('/') {
        let norm = normalize_repo_path(trimmed)?;
        Ok((format!("{norm}/"), true))
    } else {
        Ok((normalize_repo_path(raw)?, false))
    }
}

/// Pre-compiled [`BoundaryPolicy`] matcher so high-frequency directory walks,
pub struct CompiledBoundary<'a> {
    rules: Vec<(&'a ExclusionRule, CompiledPattern<'a>)>,
}

enum CompiledPattern<'a> {
    Exact(&'a str),
    DirPrefix(&'a str),
    AnySegmentDir(&'a str),
    BasenameExact(&'a str),
    BasenamePrefix(&'a str),
    BasenameSuffix(&'a str),
    Glob { raw: &'a str, is_dir_rule: bool },
}

impl<'a> CompiledPattern<'a> {
    fn compile(pattern: &'a str) -> Option<Self> {
        if !valid_boundary_pattern(pattern) {
            return None;
        }
        let is_dir_rule = pattern.ends_with("/**");
        let raw = pattern.trim_end_matches('/');
        if !raw.contains('*') && !raw.contains('?') {
            return Some(Self::Exact(raw));
        }
        if let Some(segment) = raw.strip_prefix("**/").and_then(|s| s.strip_suffix("/**"))
            && !segment.is_empty()
            && !segment.contains('/')
            && !segment.contains('*')
            && !segment.contains('?')
            && segment != "__probe__"
        {
            return Some(Self::AnySegmentDir(segment));
        }
        if is_dir_rule
            && let Some(prefix) = raw.strip_suffix("/**")
            && !prefix.is_empty()
            && !prefix.contains('*')
            && !prefix.contains('?')
            && !prefix.contains("//")
        {
            return Some(Self::DirPrefix(prefix));
        }
        if let Some(base) = raw.strip_prefix("**/")
            && !base.is_empty()
            && !base.contains('/')
        {
            if !base.contains('*') && !base.contains('?') {
                return Some(Self::BasenameExact(base));
            }
            if let Some(prefix) = base.strip_suffix('*')
                && !prefix.contains('*')
                && !prefix.contains('?')
            {
                return Some(Self::BasenamePrefix(prefix));
            }
            if let Some(suffix) = base.strip_prefix('*')
                && !suffix.contains('*')
                && !suffix.contains('?')
            {
                return Some(Self::BasenameSuffix(suffix));
            }
        }
        Some(Self::Glob {
            raw: pattern,
            is_dir_rule,
        })
    }

    fn matches(&self, trimmed: &str, basename: &str) -> bool {
        match *self {
            Self::Exact(pattern) => trimmed == pattern,
            Self::DirPrefix(prefix) => {
                trimmed == prefix
                    || (trimmed.starts_with(prefix)
                        && trimmed.as_bytes().get(prefix.len()) == Some(&b'/'))
            }
            Self::AnySegmentDir(segment) => {
                !trimmed.is_empty()
                    && trimmed.contains(segment)
                    && trimmed.split('/').any(|part| part == segment)
            }
            Self::BasenameExact(name) => basename == name,
            Self::BasenamePrefix(prefix) => basename.starts_with(prefix),
            Self::BasenameSuffix(suffix) => basename.ends_with(suffix),
            Self::Glob { raw, .. } => glob_matches(raw, trimmed),
        }
    }

    fn matches_dir(&self, trimmed: &str) -> bool {
        match *self {
            Self::DirPrefix(_) | Self::AnySegmentDir(_) => {
                let basename = trimmed.rsplit('/').next().unwrap_or(trimmed);
                self.matches(trimmed, basename)
            }
            Self::Glob { raw, is_dir_rule } => {
                is_dir_rule
                    && (glob_matches(raw, trimmed)
                        || glob_matches(raw, &format!("{trimmed}/__probe__")))
            }
            Self::Exact(_)
            | Self::BasenameExact(_)
            | Self::BasenamePrefix(_)
            | Self::BasenameSuffix(_) => false,
        }
    }
}

impl<'a> CompiledBoundary<'a> {
    /// Compile all exclusion rules in `policy` once for repeated matching.
    #[must_use]
    pub fn new(policy: &'a BoundaryPolicy) -> Self {
        let rules = policy
            .exclusions
            .iter()
            .filter_map(|rule| {
                CompiledPattern::compile(&rule.pattern).map(|pattern| (rule, pattern))
            })
            .collect();
        Self { rules }
    }

    /// Return the first explicit [`ExclusionRule`] matching `path`, if any.
    #[must_use]
    pub fn match_exclusion(&self, path: &str) -> Option<&'a ExclusionRule> {
        let normalized = normalize_match_slashes(path);
        let trimmed = normalized.as_ref();
        let basename = trimmed.rsplit('/').next().unwrap_or(trimmed);
        self.rules
            .iter()
            .find_map(|(rule, pat)| pat.matches(trimmed, basename).then_some(*rule))
    }

    /// Return the first explicit whole-subtree directory [`ExclusionRule`]
    #[must_use]
    pub fn match_directory_exclusion(&self, dir_rel: &str) -> Option<&'a ExclusionRule> {
        let normalized = normalize_match_slashes(dir_rel);
        self.rules
            .iter()
            .find_map(|(rule, pat)| pat.matches_dir(normalized.as_ref()).then_some(*rule))
    }
}

/// Normalize leading, trailing, and repeated `/` characters in boundary paths and patterns.
fn normalize_match_slashes(raw: &str) -> Cow<'_, str> {
    let trimmed = raw.trim_matches('/');
    if trimmed.contains("//") {
        Cow::Owned(
            trimmed
                .split('/')
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("/"),
        )
    } else {
        Cow::Borrowed(trimmed)
    }
}

/// Return the first explicit [`ExclusionRule`] matching `path`, if any.
pub fn match_exclusion<'a>(policy: &'a BoundaryPolicy, path: &str) -> Option<&'a ExclusionRule> {
    let normalized = normalize_match_slashes(path);
    let trimmed = normalized.as_ref();
    policy
        .exclusions
        .iter()
        .find(|rule| valid_boundary_pattern(&rule.pattern) && glob_matches(&rule.pattern, trimmed))
}

struct Segments<'a> {
    stack: [&'a str; 32],
    len: usize,
    heap: Vec<&'a str>,
}

impl<'a> Segments<'a> {
    fn from_split(input: &'a str) -> Self {
        let mut stack = [""; 32];
        let mut len = 0usize;
        let mut heap = Vec::new();
        for part in input.split('/') {
            if heap.is_empty() && len < stack.len() {
                stack[len] = part;
                len += 1;
            } else {
                if heap.is_empty() {
                    heap.extend_from_slice(&stack[..len]);
                }
                heap.push(part);
            }
        }
        Self { stack, len, heap }
    }

    fn as_slice(&self) -> &[&'a str] {
        if self.heap.is_empty() {
            &self.stack[..self.len]
        } else {
            &self.heap
        }
    }
}

pub(crate) fn glob_matches(pattern: &str, path: &str) -> bool {
    let pattern_norm = normalize_match_slashes(pattern);
    let trimmed = pattern_norm.as_ref();
    // Collapse a run of trailing "/**" segments into one before matching:
    // consecutive `**` segments match identically, so testing every stripped
    // prefix recursively reduces to testing the collapsed pattern and its
    // single `/**` prefix, iteratively and in linear time.
    let bytes = trimmed.as_bytes();
    let mut end = trimmed.len();
    let mut collapsed = false;
    while end >= 3 && bytes[end - 3..end] == *b"/**" {
        end -= 3;
        collapsed = true;
    }
    let mut pattern = if collapsed {
        &trimmed[..end + 3]
    } else {
        trimmed
    };
    let path_norm = normalize_match_slashes(path);
    let candidate_parts = Segments::from_split(path_norm.as_ref());
    loop {
        let rule_parts = Segments::from_split(pattern);
        if match_segments(rule_parts.as_slice(), candidate_parts.as_slice()) {
            return true;
        }
        match pattern.strip_suffix("/**") {
            Some(prefix) => pattern = prefix.trim_end_matches('/'),
            None => return false,
        }
    }
}

fn match_segments(pat: &[&str], path: &[&str]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ti < path.len() {
        if pi < pat.len() && pat[pi] == "**" {
            star = Some((pi, ti));
            pi += 1;
        } else if pi < pat.len() && segment_matches(pat[pi], path[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, ti));
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == "**" {
        pi += 1;
    }
    pi == pat.len()
}

fn wildcard_match<T: PartialEq>(p: &[T], t: &[T], star: &T, qmark: &T) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx: usize = 0;

    while ti < t.len() {
        if pi < p.len() && p[pi] == *qmark {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == *star {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(s) = star_idx {
            pi = s + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == *star {
        pi += 1;
    }
    pi == p.len()
}

fn segment_matches(pattern: &str, text: &str) -> bool {
    if !pattern.as_bytes().iter().any(|&b| b == b'*' || b == b'?') {
        return pattern == text;
    }
    if pattern.is_ascii() && text.is_ascii() {
        return wildcard_match(pattern.as_bytes(), text.as_bytes(), &b'*', &b'?');
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    wildcard_match(&p, &t, &'*', &'?')
}

const MAX_EXCLUSION_PATTERN_BYTES: usize = 4096;
const MAX_EXCLUSION_PATTERN_SEGMENTS: usize = 64;

fn valid_boundary_pattern(pattern: &str) -> bool {
    pattern.len() <= MAX_EXCLUSION_PATTERN_BYTES
        && pattern.split('/').count() <= MAX_EXCLUSION_PATTERN_SEGMENTS
        && !pattern.split('/').any(str::is_empty)
}

fn validate_boundary_patterns(boundary: &BoundaryPolicy, report: &mut ConsistencyReport) {
    for rule in &boundary.exclusions {
        let pattern = rule.pattern.as_str();
        if !valid_boundary_pattern(pattern) {
            report.invalid_paths.push(format!(
                "boundary exclusion rule {:?} pattern contains an empty path segment or exceeds {MAX_EXCLUSION_PATTERN_BYTES} bytes / {MAX_EXCLUSION_PATTERN_SEGMENTS} segments",
                rule.id
            ));
        }
    }
}

fn validate_registry_with(
    registry: &FeatureRegistry,
    boundary: &CompiledBoundary<'_>,
) -> ConsistencyReport {
    let mut report = ConsistencyReport::default();
    validate_boundary_patterns(&registry.boundary, &mut report);
    let known_ids = collect_feature_ids(registry, &mut report);

    let mut parent_edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut depends_edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut contains_edges: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut hierarchy_children: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for feature in &registry.features {
        validate_feature_files(feature, boundary, &mut report);
        validate_feature_links(
            feature,
            &known_ids,
            &mut hierarchy_children,
            &mut parent_edges,
            &mut depends_edges,
            &mut contains_edges,
            &mut report,
        );
    }

    let mut root_anchored: BTreeSet<String> = BTreeSet::new();
    let mut queue: Vec<String> = Vec::new();
    for feature in &registry.features {
        if !feature.id.trim().is_empty()
            && feature.kind.may_be_root()
            && root_anchored.insert(feature.id.clone())
        {
            queue.push(feature.id.clone());
        }
    }
    while let Some(curr) = queue.pop() {
        if let Some(children) = hierarchy_children.get(&curr) {
            for child in children {
                if root_anchored.insert(child.clone()) {
                    queue.push(child.clone());
                }
            }
        }
    }
    for feature in &registry.features {
        if !feature.id.trim().is_empty()
            && !feature.kind.may_be_root()
            && !root_anchored.contains(&feature.id)
        {
            report.orphan_features.push(feature.id.clone());
        }
    }

    for (label, edges) in [
        ("parent", &parent_edges),
        ("depends_on", &depends_edges),
        ("contains", &contains_edges),
    ] {
        detect_cycles(label, &known_ids, edges, &mut report.cycle_errors);
    }
    detect_mixed_hierarchy_cycles(
        &known_ids,
        &parent_edges,
        &contains_edges,
        &mut report.cycle_errors,
    );
    for v in [
        &mut report.orphan_features,
        &mut report.dangling_relations,
        &mut report.self_links,
        &mut report.cycle_errors,
        &mut report.invalid_paths,
    ] {
        sort_and_dedup(v);
    }
    report
}

fn sort_and_dedup(values: &mut Vec<String>) {
    values.sort();
    values.dedup();
}

fn collect_feature_ids(
    registry: &FeatureRegistry,
    report: &mut ConsistencyReport,
) -> BTreeSet<String> {
    let mut known_ids: BTreeSet<String> = BTreeSet::new();
    let mut dup_ids: BTreeSet<String> = BTreeSet::new();
    for feature in &registry.features {
        if feature.id.trim().is_empty() {
            report
                .invalid_paths
                .push("feature has an empty id".to_string());
            continue;
        }
        if !known_ids.insert(feature.id.clone()) {
            dup_ids.insert(feature.id.clone());
        }
    }
    report.duplicate_feature_ids = dup_ids.into_iter().collect();
    known_ids
}

/// Returns true when a `provenance.artifacts` or `provenance.tests` entry looks
pub fn looks_like_repo_path(raw: &str) -> bool {
    const PATH_EXTS: &[&str] = &[
        ".md", ".rs", ".ts", ".tsx", ".js", ".mjs", ".json", ".toml", ".yaml", ".yml", ".sh",
        ".py", ".sql", ".txt", ".css", ".html", ".env", ".key", ".pem", ".gpg",
    ];
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) || trimmed.contains("://") {
        return false;
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || (trimmed.starts_with('.') && trimmed.len() > 1)
    {
        return true;
    }
    PATH_EXTS.iter().any(|ext| trimmed.ends_with(ext))
}

fn validate_feature_files(
    feature: &FeatureNode,
    boundary: &CompiledBoundary<'_>,
    report: &mut ConsistencyReport,
) {
    let mut check = |raw: &str, label: &str, seen: Option<&mut BTreeSet<String>>| {
        match normalize_repo_path(raw) {
            Ok(norm) => {
                if let Some(s) = seen
                    && !s.insert(norm.clone())
                {
                    report
                        .invalid_paths
                        .push(format!("{}: duplicate {label} {norm:?}", feature.id));
                }
                if let Some(rule) = boundary.match_exclusion(&norm) {
                    report.invalid_paths.push(format!(
                        "{}: {label} {norm:?} matches exclusion rule {:?} ({})",
                        feature.id, rule.id, rule.reason
                    ));
                }
            }
            Err(err) => report
                .invalid_paths
                .push(format!("{}: invalid {label} {raw:?}: {err}", feature.id)),
        }
    };
    let mut seen = BTreeSet::new();
    for raw in &feature.files {
        check(raw, "file path", Some(&mut seen));
    }
    for (label, entries) in [
        ("provenance.artifacts path", &feature.provenance.artifacts),
        ("provenance.tests path", &feature.provenance.tests),
    ] {
        for raw in entries.iter().filter(|p| looks_like_repo_path(p)) {
            check(raw, label, None);
        }
    }
}

fn validate_feature_links(
    feature: &FeatureNode,
    known_ids: &BTreeSet<String>,
    hierarchy_children: &mut BTreeMap<String, Vec<String>>,
    parent_edges: &mut BTreeMap<String, Vec<String>>,
    depends_edges: &mut BTreeMap<String, Vec<String>>,
    contains_edges: &mut BTreeMap<String, Vec<String>>,
    report: &mut ConsistencyReport,
) {
    if let Some(parent) = &feature.parent {
        if parent == &feature.id {
            report
                .self_links
                .push(format!("{}: parent points to itself", feature.id));
        } else if !known_ids.contains(parent) {
            report
                .dangling_relations
                .push(format!("{}: parent {parent:?} does not exist", feature.id));
        } else {
            parent_edges
                .entry(feature.id.clone())
                .or_default()
                .push(parent.clone());
            hierarchy_children
                .entry(parent.clone())
                .or_default()
                .push(feature.id.clone());
        }
    }

    for rel in &feature.relations {
        if rel.target == feature.id {
            report.self_links.push(format!(
                "{}: relation {:?} points to itself",
                feature.id, rel.kind
            ));
            continue;
        }
        if !known_ids.contains(&rel.target) {
            report.dangling_relations.push(format!(
                "{}: relation {:?} target {:?} does not exist",
                feature.id, rel.kind, rel.target
            ));
            continue;
        }
        match rel.kind {
            RelationKind::DependsOn => {
                depends_edges
                    .entry(feature.id.clone())
                    .or_default()
                    .push(rel.target.clone());
            }
            RelationKind::Contains => {
                hierarchy_children
                    .entry(feature.id.clone())
                    .or_default()
                    .push(rel.target.clone());
                contains_edges
                    .entry(feature.id.clone())
                    .or_default()
                    .push(rel.target.clone());
            }
            _ => {}
        }
    }
}

fn detect_cycles(
    label: &str,
    nodes: &BTreeSet<String>,
    edges: &BTreeMap<String, Vec<String>>,
    out: &mut Vec<String>,
) {
    let mut color: BTreeMap<&str, u8> = BTreeMap::new();
    let mut stack: Vec<&str> = Vec::new();

    for start in nodes {
        if color.get(start.as_str()).copied().unwrap_or(0) != 0 {
            continue;
        }
        dfs_cycle(label, start.as_str(), edges, &mut color, &mut stack, out);
    }
}

fn dfs_cycle<'a>(
    label: &str,
    node: &'a str,
    edges: &'a BTreeMap<String, Vec<String>>,
    color: &mut BTreeMap<&'a str, u8>,
    stack: &mut Vec<&'a str>,
    out: &mut Vec<String>,
) {
    color.insert(node, 1);
    stack.push(node);

    if let Some(neighbors) = edges.get(node) {
        for next in neighbors {
            match color.get(next.as_str()).copied().unwrap_or(0) {
                0 => dfs_cycle(label, next.as_str(), edges, color, stack, out),
                1 => {
                    if let Some(pos) = stack.iter().position(|entry| *entry == next.as_str()) {
                        let mut cycle: Vec<&str> = stack[pos..].to_vec();
                        cycle.push(next.as_str());
                        out.push(format!("{label} cycle: {}", cycle.join(" -> ")));
                    }
                }
                _ => {}
            }
        }
    }

    stack.pop();
    color.insert(node, 2);
}

fn detect_mixed_hierarchy_cycles(
    nodes: &BTreeSet<String>,
    parent_edges: &BTreeMap<String, Vec<String>>,
    contains_edges: &BTreeMap<String, Vec<String>>,
    out: &mut Vec<String>,
) {
    // Normalize both links to child -> parent so a valid pair declared both ways
    // (parent field plus contains relation) is one edge, not a two-node cycle.
    let mut edges: BTreeMap<String, Vec<(String, bool)>> = BTreeMap::new();
    for (child, parents) in parent_edges {
        for parent in parents {
            edges
                .entry(child.clone())
                .or_default()
                .push((parent.clone(), false));
        }
    }
    for (parent, children) in contains_edges {
        for child in children {
            edges
                .entry(child.clone())
                .or_default()
                .push((parent.clone(), true));
        }
    }
    let mut color: BTreeMap<&str, u8> = BTreeMap::new();
    let mut stack: Vec<&str> = Vec::new();
    let mut kinds: Vec<bool> = Vec::new();
    for start in nodes {
        if color.get(start.as_str()).copied().unwrap_or(0) == 0 {
            dfs_mixed_hierarchy_cycles(
                start.as_str(),
                &edges,
                &mut color,
                &mut stack,
                &mut kinds,
                out,
            );
        }
    }
}

fn dfs_mixed_hierarchy_cycles<'a>(
    node: &'a str,
    edges: &'a BTreeMap<String, Vec<(String, bool)>>,
    color: &mut BTreeMap<&'a str, u8>,
    stack: &mut Vec<&'a str>,
    kinds: &mut Vec<bool>,
    out: &mut Vec<String>,
) {
    color.insert(node, 1);
    stack.push(node);
    if let Some(neighbors) = edges.get(node) {
        for (next, contains) in neighbors {
            match color.get(next.as_str()).copied().unwrap_or(0) {
                0 => {
                    kinds.push(*contains);
                    dfs_mixed_hierarchy_cycles(next.as_str(), edges, color, stack, kinds, out);
                    kinds.pop();
                }
                1 => {
                    if let Some(pos) = stack.iter().position(|entry| *entry == next.as_str()) {
                        let mut has_contains = *contains;
                        let mut has_parent = !*contains;
                        for kind in &kinds[pos..] {
                            if *kind {
                                has_contains = true;
                            } else {
                                has_parent = true;
                            }
                        }
                        if has_contains && has_parent {
                            let mut cycle: Vec<&str> = stack[pos..].to_vec();
                            cycle.push(next.as_str());
                            out.push(format!("hierarchy cycle: {}", cycle.join(" -> ")));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    stack.pop();
    color.insert(node, 2);
}

/// Run a complete, deterministic coverage and consistency scan comparing a
pub fn scan_coverage(
    registry: &FeatureRegistry,
    inventory: &[InventoryEntry],
    scanned_at_ms: i64,
) -> ScanReport {
    let compiled_boundary = CompiledBoundary::new(&registry.boundary);
    let mut consistency = validate_registry_with(registry, &compiled_boundary);
    let (in_scope_map, excluded_files) =
        partition_inventory(&compiled_boundary, inventory, &mut consistency);
    let (feature_to_files, file_to_features, stale_map) =
        index_registry_files(registry, &compiled_boundary, &in_scope_map);

    // Prepared lexical indexes split paths once per distinct path instead of
    // re-splitting inside every scoring comparison. They are built lazily only
    // when the corresponding scoring pass has work to do; scoring formulas
    // and ordering remain exactly as before.
    let unassociated_files =
        collect_wild_files(&in_scope_map, &file_to_features, &feature_to_files);
    let unassociated_paths: BTreeSet<&str> =
        unassociated_files.iter().map(|f| f.path.as_str()).collect();
    let mut rename_index = if stale_map.is_empty() {
        None
    } else {
        Some(RenameInvertedIndex::from_inventory(
            &in_scope_map,
            &unassociated_paths,
        ))
    };
    let stale_references: Vec<StaleFileReference> = stale_map
        .into_iter()
        .map(|(stale_path, referencing)| StaleFileReference {
            rename_candidates: rename_index
                .as_mut()
                .map_or_else(Vec::new, |index| index.candidates_for(&stale_path)),
            path: stale_path,
            referencing_features: referencing.into_iter().collect(),
        })
        .collect();

    let bidirectional_index = BidirectionalIndex {
        feature_to_files: feature_to_files
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect(),
        file_to_features: file_to_features
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect(),
    };

    sort_and_dedup(&mut consistency.invalid_paths);

    let multi_feature_files = bidirectional_index
        .file_to_features
        .values()
        .filter(|features| features.len() >= 2)
        .count();
    let invalid_relations = consistency.dangling_relations.len()
        + consistency.self_links.len()
        + consistency.cycle_errors.len()
        + consistency.duplicate_feature_ids.len()
        + consistency.invalid_paths.len();

    let counts = ScanCounts {
        total_seen: in_scope_map.len() + excluded_files.len(),
        in_scope: in_scope_map.len(),
        covered: bidirectional_index.file_to_features.len(),
        unassociated_wild: unassociated_files.len(),
        stale_references: stale_references.len(),
        explicit_exclusions: excluded_files.len(),
        multi_feature_files,
        orphan_features: consistency.orphan_features.len(),
        invalid_relations,
    };

    ScanReport {
        schema_version: SCHEMA_VERSION,
        scanned_at_ms,
        initiative_id: registry.initiative_id.clone(),
        boundary: registry.boundary.clone(),
        counts,
        unassociated_files,
        stale_references,
        excluded_files,
        bidirectional_index,
        consistency,
    }
}

fn partition_inventory(
    boundary: &CompiledBoundary<'_>,
    inventory: &[InventoryEntry],
    consistency: &mut ConsistencyReport,
) -> (BTreeMap<String, InventoryEntry>, Vec<ExcludedFileEntry>) {
    let mut in_scope_map: BTreeMap<String, InventoryEntry> = BTreeMap::new();
    let mut excluded_map: BTreeMap<String, ExcludedFileEntry> = BTreeMap::new();

    for entry in inventory {
        let Ok((norm, is_dir_sentinel)) = normalize_inventory_path(&entry.path) else {
            consistency
                .invalid_paths
                .push(format!("inventory path {:?} is invalid", entry.path));
            continue;
        };
        if let Some(rule) = boundary.match_exclusion(&norm) {
            excluded_map
                .entry(norm.clone())
                .or_insert_with(|| ExcludedFileEntry {
                    path: norm,
                    rule_id: rule.id.clone(),
                    category: rule.category.clone(),
                    reason: rule.reason.clone(),
                });
            continue;
        }
        if is_dir_sentinel {
            continue;
        }
        in_scope_map.insert(
            norm.clone(),
            InventoryEntry {
                path: norm,
                tracked: entry.tracked,
                size_bytes: entry.size_bytes,
                sha256: entry.sha256.clone(),
            },
        );
    }

    (in_scope_map, excluded_map.into_values().collect())
}

type IndexedFiles = (
    BTreeMap<String, BTreeSet<String>>,
    BTreeMap<String, BTreeSet<String>>,
    BTreeMap<String, BTreeSet<String>>,
);

fn index_registry_files(
    registry: &FeatureRegistry,
    boundary: &CompiledBoundary<'_>,
    in_scope_map: &BTreeMap<String, InventoryEntry>,
) -> IndexedFiles {
    let (mut feature_to_files, mut file_to_features, mut stale_map): IndexedFiles =
        Default::default();
    let valid_norm = |raw: &str| {
        normalize_repo_path(raw)
            .ok()
            .filter(|n| boundary.match_exclusion(n).is_none())
    };
    for feature in &registry.features {
        let files_set = feature_to_files.entry(feature.id.clone()).or_default();
        for norm in feature.files.iter().filter_map(|p| valid_norm(p)) {
            if in_scope_map.contains_key(&norm) {
                files_set.insert(norm.clone());
                file_to_features
                    .entry(norm)
                    .or_default()
                    .insert(feature.id.clone());
            } else {
                stale_map
                    .entry(norm)
                    .or_default()
                    .insert(feature.id.clone());
            }
        }
        for norm in feature
            .provenance
            .artifacts
            .iter()
            .chain(&feature.provenance.tests)
            .filter(|p| looks_like_repo_path(p))
            .filter_map(|p| valid_norm(p))
            .filter(|n| !in_scope_map.contains_key(n))
        {
            stale_map
                .entry(norm)
                .or_default()
                .insert(feature.id.clone());
        }
    }
    (feature_to_files, file_to_features, stale_map)
}

fn collect_wild_files(
    in_scope_map: &BTreeMap<String, InventoryEntry>,
    file_to_features: &BTreeMap<String, BTreeSet<String>>,
    feature_to_files: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<WildFileFinding> {
    let mut unassociated_files = Vec::new();
    // Built on the first wild file so fully-covered scans pay no preparation.
    // The directory trie + inverted prefix index turn the former
    // wild×feature×file segment scan into a chain walk with integer ids.
    let mut suggest_scorer: Option<SuggestScorer<'_>> = None;
    for (path, entry) in in_scope_map {
        if file_to_features.contains_key(path) {
            continue;
        }
        let scorer = suggest_scorer
            .get_or_insert_with(|| SuggestScorer::new(SuggestTrie::from_files(feature_to_files)));
        let reason = if entry.tracked {
            "In-scope git-tracked file has no feature association in the registry".to_string()
        } else {
            "In-scope untracked file exists on disk with no feature association in the registry"
                .to_string()
        };
        let top_dir = path.split_once('/').map_or("(repo-root)", |(top, _)| top);
        let evidence = vec![
            format!("git_tracked={}", entry.tracked),
            format!("size_bytes={}", entry.size_bytes),
            format!("top_dir={top_dir}"),
            "matched_exclusion=none".to_string(),
        ];
        unassociated_files.push(WildFileFinding {
            path: path.clone(),
            tracked: entry.tracked,
            size_bytes: entry.size_bytes,
            reason,
            evidence,
            suggested_features: scorer.suggest(path),
        });
    }
    unassociated_files
}

/// Associate an existing in-scope file with one or more genuine feature nodes
pub fn associate_file(
    registry: &mut FeatureRegistry,
    path: &str,
    feature_ids: &[String],
    inventory: &[InventoryEntry],
) -> Result<AssociationUpdate, String> {
    let norm = normalize_repo_path(path)?;
    if let Some(rule) = match_exclusion(&registry.boundary, &norm) {
        return Err(format!(
            "cannot associate excluded file {norm:?}: matched rule {:?} ({})",
            rule.id, rule.reason
        ));
    }

    let exists_in_inventory = inventory
        .iter()
        .any(|entry| normalize_repo_path(&entry.path).is_ok_and(|candidate| candidate == norm));
    if !exists_in_inventory {
        return Err(format!(
            "file {norm:?} does not exist in the current project inventory"
        ));
    }

    let mut requested: Vec<String> = Vec::new();
    for fid in feature_ids {
        let trimmed = fid.trim();
        if trimmed.is_empty() {
            return Err("feature id must not be empty".to_string());
        }
        if !requested.iter().any(|existing| existing == trimmed) {
            requested.push(trimmed.to_string());
        }
    }
    if requested.is_empty() {
        return Err("at least one genuine feature id is required".to_string());
    }

    let mut id_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for feature in &registry.features {
        *id_counts.entry(feature.id.as_str()).or_insert(0) += 1;
    }
    for fid in &requested {
        match id_counts.get(fid.as_str()).copied().unwrap_or(0) {
            0 => return Err(format!("unknown feature id {fid:?}")),
            1 => {}
            _ => {
                return Err(format!(
                    "ambiguous duplicate feature id {fid:?} in registry"
                ));
            }
        }
    }

    let mut added_to_features = Vec::new();
    let mut already_associated_features = Vec::new();

    for feature in &mut registry.features {
        if !requested.iter().any(|fid| fid == &feature.id) {
            continue;
        }
        let already = feature
            .files
            .iter()
            .any(|existing| normalize_repo_path(existing).is_ok_and(|p| p == norm));
        if already {
            already_associated_features.push(feature.id.clone());
        } else {
            feature.files.push(norm.clone());
            feature.files.sort();
            feature.files.dedup();
            added_to_features.push(feature.id.clone());
        }
    }

    let mut all_associated_features: Vec<String> = registry
        .features
        .iter()
        .filter(|feature| {
            feature
                .files
                .iter()
                .any(|existing| normalize_repo_path(existing).is_ok_and(|p| p == norm))
        })
        .map(|feature| feature.id.clone())
        .collect();
    all_associated_features.sort();
    added_to_features.sort();
    already_associated_features.sort();

    Ok(AssociationUpdate {
        path: norm,
        added_to_features,
        already_associated_features,
        all_associated_features,
    })
}

/// Zero-allocation lexical decomposition of a normalized repository path.
///
/// The returned slices reproduce the exact `rsplit` / `split('.')` semantics of
/// the former pre-split helper, including the leading-dot stem edge case (for
/// example `.env` yields an empty stem).
fn lexical_fields(path: &str) -> (&str, &str, &str) {
    let basename = path.rsplit('/').next().unwrap_or(path);
    let parent_dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let stem = basename.split('.').next().unwrap_or(basename);
    (basename, parent_dir, stem)
}

/// Interns directory-segment text to a compact content-addressed integer id so
/// the hot scoring loop compares integers instead of byte strings.
fn intern_segment<'a>(map: &mut HashMap<&'a str, usize>, segment: &'a str) -> usize {
    if let Some(&id) = map.get(segment) {
        return id;
    }
    let id = map.len();
    map.insert(segment, id);
    id
}

/// One node of the deduplicated directory trie. `subtree` lists every feature
/// owning at least one file below this directory together with that file count;
/// it is sorted by feature id to keep traversal deterministic.
#[derive(Debug)]
struct DirectoryNode {
    parent: usize,
    depth: usize,
    children: HashMap<usize, usize>,
    subtree: Vec<(usize, usize)>,
}

/// Build-only trie node carrying the per-feature subtree-count accumulator.
#[derive(Debug)]
struct TrieBuilderNode {
    parent: usize,
    depth: usize,
    children: HashMap<usize, usize>,
    counts: HashMap<usize, usize>,
}

/// Integer directory trie over every feature-owned file's parent directory.
///
/// Feature ids are assigned in sorted `feature_to_files` iteration order, so
/// numeric id order equals lexicographic feature-id order and the original
/// tie-break is preserved without string comparisons in the hot loop.
#[derive(Debug)]
struct SuggestTrie<'a> {
    feature_ids: Vec<&'a str>,
    segment_ids: HashMap<&'a str, usize>,
    nodes: Vec<DirectoryNode>,
}

impl<'a> SuggestTrie<'a> {
    fn from_files(feature_to_files: &'a BTreeMap<String, BTreeSet<String>>) -> Self {
        let feature_ids: Vec<&'a str> = feature_to_files.keys().map(String::as_str).collect();
        let mut segment_ids: HashMap<&'a str, usize> = HashMap::new();
        let mut builders = vec![TrieBuilderNode {
            parent: 0,
            depth: 0,
            children: HashMap::new(),
            counts: HashMap::new(),
        }];

        for (feature_id, (_id, files)) in feature_to_files.iter().enumerate() {
            for raw_file in files {
                let file = raw_file.as_str();
                let terminal = match file.rsplit_once('/') {
                    Some((dir, _)) if !dir.is_empty() => {
                        Self::directory_node(&mut builders, &mut segment_ids, dir)
                    }
                    _ => 0,
                };
                // Count this file at its exact directory and every ancestor,
                // producing the subtree totals behind the `dir_matches` score.
                let mut node = terminal;
                loop {
                    *builders[node].counts.entry(feature_id).or_insert(0) += 1;
                    if node == 0 {
                        break;
                    }
                    node = builders[node].parent;
                }
            }
        }

        let nodes = builders
            .into_iter()
            .map(|builder| {
                let mut subtree: Vec<(usize, usize)> = builder.counts.into_iter().collect();
                subtree.sort_unstable_by_key(|&(feature_id, _)| feature_id);
                DirectoryNode {
                    parent: builder.parent,
                    depth: builder.depth,
                    children: builder.children,
                    subtree,
                }
            })
            .collect();

        Self {
            feature_ids,
            segment_ids,
            nodes,
        }
    }

    fn directory_node(
        builders: &mut Vec<TrieBuilderNode>,
        segment_ids: &mut HashMap<&'a str, usize>,
        dir: &'a str,
    ) -> usize {
        let mut node = 0;
        for segment in dir.split('/') {
            let segment_id = intern_segment(segment_ids, segment);
            if let Some(&child) = builders[node].children.get(&segment_id) {
                node = child;
                continue;
            }
            let depth = builders[node].depth + 1;
            let child = builders.len();
            builders[node].children.insert(segment_id, child);
            builders.push(TrieBuilderNode {
                parent: node,
                depth,
                children: HashMap::new(),
                counts: HashMap::new(),
            });
            node = child;
        }
        node
    }
}

/// Insert `(feature_id, file_count)` into a vector kept sorted by file count
/// descending then feature id ascending, capped at the best five entries.
fn insert_top_five(top: &mut Vec<(usize, usize)>, feature_id: usize, count: usize) {
    let position = top
        .iter()
        .position(|&(existing_id, existing_count)| {
            existing_count < count || (existing_count == count && existing_id > feature_id)
        })
        .unwrap_or(top.len());
    top.insert(position, (feature_id, count));
    if top.len() > 5 {
        top.pop();
    }
}

/// Per-scan state answering wild-file suggestions against a [`SuggestTrie`].
///
/// A generation stamp marks features already claimed by a deeper prefix so
/// each feature contributes exactly once to the ordered Top-5.
#[derive(Debug)]
struct SuggestScorer<'a> {
    trie: SuggestTrie<'a>,
    claimed: Vec<u64>,
    generation: u64,
}

impl<'a> SuggestScorer<'a> {
    fn new(trie: SuggestTrie<'a>) -> Self {
        let claimed = vec![0; trie.feature_ids.len()];
        Self {
            trie,
            claimed,
            generation: 0,
        }
    }

    fn render(&self, picked: &[usize]) -> Vec<String> {
        picked
            .iter()
            .map(|&feature_id| self.trie.feature_ids[feature_id].to_string())
            .collect()
    }

    fn suggest(&mut self, target: &str) -> Vec<String> {
        // A root-level file has an empty directory prefix and shares no
        // directory segment with any feature file, matching the old scorer.
        let Some(dir) = target.rsplit_once('/').map(|(dir, _)| dir) else {
            return Vec::new();
        };
        let target_depth = dir.split('/').count();

        self.generation += 1;
        let generation = self.generation;
        let trie = &self.trie;

        // Follow the target directory prefix as far as the feature trie goes.
        let mut node = 0;
        for segment in dir.split('/') {
            let Some(&segment_id) = trie.segment_ids.get(segment) else {
                break;
            };
            let Some(&child) = trie.nodes[node].children.get(&segment_id) else {
                break;
            };
            node = child;
        }
        let matched_depth = trie.nodes[node].depth;
        if matched_depth == 0 {
            return Vec::new();
        }

        let mut picked: Vec<usize> = Vec::with_capacity(5);
        let exact_directory = matched_depth == target_depth;

        if exact_directory {
            // The deepest group is the exact target directory. Its order is
            // file count descending then feature id ascending; keep only the
            // best five while still claiming every member for shallower walks.
            let mut top: Vec<(usize, usize)> = Vec::with_capacity(5);
            for &(feature_id, count) in &trie.nodes[node].subtree {
                self.claimed[feature_id] = generation;
                insert_top_five(&mut top, feature_id, count);
            }
            for &(feature_id, _) in &top {
                picked.push(feature_id);
            }
            if picked.len() == 5 {
                return self.render(&picked);
            }
        } else {
            // No feature reaches the full target depth: every feature at this
            // deepest prefix ties on dir_matches=0 and orders by id ascending.
            for &(feature_id, _count) in &trie.nodes[node].subtree {
                if self.claimed[feature_id] == generation {
                    continue;
                }
                self.claimed[feature_id] = generation;
                if picked.len() < 5 {
                    picked.push(feature_id);
                }
            }
            if picked.len() == 5 {
                return self.render(&picked);
            }
        }

        // Walk the remaining ancestor prefixes shallow-wards. Each newly seen
        // feature has a smaller best_prefix and dir_matches=0, so id ascending
        // is the only remaining tie-break.
        let mut ancestor = trie.nodes[node].parent;
        while ancestor != 0 {
            for &(feature_id, _count) in &trie.nodes[ancestor].subtree {
                if self.claimed[feature_id] == generation {
                    continue;
                }
                self.claimed[feature_id] = generation;
                if picked.len() < 5 {
                    picked.push(feature_id);
                    if picked.len() == 5 {
                        return self.render(&picked);
                    }
                }
            }
            ancestor = trie.nodes[ancestor].parent;
        }

        self.render(&picked)
    }
}

/// Content-addressable interner for the lexical fields used by rename scoring.
#[derive(Debug, Default)]
struct FieldInterner<'a> {
    ids: HashMap<&'a str, usize>,
}

impl<'a> FieldInterner<'a> {
    fn intern(&mut self, value: &'a str) -> usize {
        if let Some(&id) = self.ids.get(value) {
            return id;
        }
        let id = self.ids.len();
        self.ids.insert(value, id);
        id
    }

    fn lookup(&self, value: &str) -> Option<usize> {
        self.ids.get(value).copied()
    }
}

/// Inverted index over inventory paths for stale-reference rename candidates.
///
/// Instead of rescanning every inventory path for each stale reference, the
/// score-relevant keys (basename, `(parent_dir, stem)`, parent_dir) map to
/// candidate id posting lists. Candidate ids follow `BTreeMap` key order,
/// i.e. lexicographic path order, which is exactly the final path tie-break.
#[derive(Debug)]
struct RenameInvertedIndex<'a> {
    paths: Vec<&'a str>,
    unassociated: Vec<bool>,
    by_name: HashMap<usize, Vec<usize>>,
    by_dir_stem: HashMap<(usize, usize), Vec<usize>>,
    by_dir: HashMap<usize, Vec<usize>>,
    fields: FieldInterner<'a>,
    claimed: Vec<u64>,
    generation: u64,
}

impl<'a> RenameInvertedIndex<'a> {
    fn from_inventory(
        in_scope_map: &'a BTreeMap<String, InventoryEntry>,
        unassociated_paths: &BTreeSet<&str>,
    ) -> Self {
        let mut fields = FieldInterner::default();
        let mut by_name: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut by_dir_stem: HashMap<(usize, usize), Vec<usize>> = HashMap::new();
        let mut by_dir: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut paths = Vec::with_capacity(in_scope_map.len());
        let mut unassociated = Vec::with_capacity(in_scope_map.len());

        for (candidate_id, raw_path) in in_scope_map.keys().enumerate() {
            let path = raw_path.as_str();
            let (name, dir, stem) = lexical_fields(path);
            let name_id = fields.intern(name);
            let dir_id = fields.intern(dir);
            let stem_id = fields.intern(stem);
            paths.push(path);
            unassociated.push(unassociated_paths.contains(path));
            by_name.entry(name_id).or_default().push(candidate_id);
            by_dir_stem
                .entry((dir_id, stem_id))
                .or_default()
                .push(candidate_id);
            by_dir.entry(dir_id).or_default().push(candidate_id);
        }

        let claimed = vec![0; paths.len()];
        Self {
            paths,
            unassociated,
            by_name,
            by_dir_stem,
            by_dir,
            fields,
            claimed,
            generation: 0,
        }
    }

    fn candidates_for(&mut self, stale_path: &str) -> Vec<String> {
        let (stale_name, stale_dir, stale_stem) = lexical_fields(stale_path);
        self.generation += 1;
        let generation = self.generation;
        let mut scored: Vec<(u8, usize)> = Vec::new();

        // Tier 1: identical basename -> 4 (unassociated) / 3 (associated).
        if let Some(name_id) = self.fields.lookup(stale_name)
            && let Some(list) = self.by_name.get(&name_id)
        {
            for &candidate_id in list {
                self.claimed[candidate_id] = generation;
                let score = if self.unassociated[candidate_id] {
                    4
                } else {
                    3
                };
                scored.push((score, candidate_id));
            }
        }

        if !stale_dir.is_empty() {
            // Tier 2: same parent directory and stem (basename differs, since
            // basename matches were already claimed) -> 3 / 2.
            if let (Some(dir_id), Some(stem_id)) = (
                self.fields.lookup(stale_dir),
                self.fields.lookup(stale_stem),
            ) && let Some(list) = self.by_dir_stem.get(&(dir_id, stem_id))
            {
                for &candidate_id in list {
                    if self.claimed[candidate_id] == generation {
                        continue;
                    }
                    self.claimed[candidate_id] = generation;
                    let score = if self.unassociated[candidate_id] {
                        3
                    } else {
                        2
                    };
                    scored.push((score, candidate_id));
                }
            }

            // Tier 3: unassociated candidate sharing only the parent dir -> 1.
            if let Some(dir_id) = self.fields.lookup(stale_dir)
                && let Some(list) = self.by_dir.get(&dir_id)
            {
                for &candidate_id in list {
                    if self.claimed[candidate_id] == generation || !self.unassociated[candidate_id]
                    {
                        continue;
                    }
                    self.claimed[candidate_id] = generation;
                    scored.push((1, candidate_id));
                }
            }
        }

        // Candidate ids follow BTreeMap key order (lexicographic path order),
        // so the id tie-break is identical to sorting by path string.
        scored.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        scored
            .into_iter()
            .take(5)
            .map(|(_, candidate_id)| self.paths[candidate_id].to_string())
            .collect()
    }
}

#[cfg(test)]
#[path = "feature_coverage_tests.rs"]
mod tests;

#[cfg(test)]
mod audit102_tests {
    use super::*;

    #[test]
    fn boundary_patterns_reject_empty_segments() {
        for bad in ["crates/**//**", "crates///**"] {
            let mut p = BoundaryPolicy::default_generic_boundary("t");
            p.exclusions = vec![ExclusionRule {
                id: "x".into(),
                pattern: bad.into(),
                category: "t".into(),
                reason: "t".into(),
            }];
            assert!(!valid_boundary_pattern(bad) && CompiledPattern::compile(bad).is_none());
            let c = CompiledBoundary::new(&p);
            assert!(
                c.match_exclusion("crates/a").is_none()
                    && match_exclusion(&p, "crates/a").is_none()
            );
        }
    }
}
