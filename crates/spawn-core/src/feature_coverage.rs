//! Pure feature-map coverage, bidirectional indexing, wild-file ("野文件")
//! detection, stale-reference reporting, and registry consistency checks.
//!
//! This module performs **no IO**: filesystem walking, git inspection, CLI
//! argument handling, and atomic persistence live in `spawn-cli`
//! (`feature_inventory`). All invariants here are deterministic and directly
//! reusable as a library boundary.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Current schema version for the feature coverage registry and scan reports.
pub const SCHEMA_VERSION: u32 = 1;

/// One explicit exclusion rule disclosing why a matching path is outside
/// project feature coverage.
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
/// in scope and which paths are explicitly excluded (and therefore never
/// counted as covered or listed as unassociated wild files).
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

/// Exclusion rule ids [`BoundaryPolicy::default_generic_boundary`] holds
/// and [`BoundaryPolicy::default_spawn_boundary`] leaves out: Spawn's own
/// build outputs are named exactly (`target/**`, `web/dist/**`).
const GENERIC_ONLY_EXCLUSIONS: [&str; 2] = ["dist-build-output", "build-output"];

impl BoundaryPolicy {
    /// Default disclosed file-universe boundary usable by any repository
    /// (`project_name`): every tracked and untracked in-scope file, less VCS
    /// internals, build outputs (`target/`, `dist/`, `build/`), installed
    /// dependencies, secrets (`.env*`, keys, certificates), and OS/editor
    /// temporary files. Nothing in it names one project's layout.
    pub fn default_generic_boundary(project_name: &str) -> Self {
        Self {
            project_name: project_name.to_string(),
            description: "All tracked project files inside the repository root, plus any newly created untracked in-scope files. Derived build outputs, VCS internals, third-party installed dependencies, local OS/editor temporary files, and secrets/credentials are explicitly excluded and never counted as covered.".to_string(),
            included_categories: vec![
                "tracked-source".to_string(),
                "tests".to_string(),
                "docs".to_string(),
                "config".to_string(),
                "assets".to_string(),
                "untracked-in-scope-artifacts".to_string(),
            ],
            exclusions: vec![
            ExclusionRule {
                id: "vcs-metadata".to_string(),
                pattern: ".git/**".to_string(),
                category: "vcs".to_string(),
                reason: "Git internal object store and repository metadata are never feature artifacts.".to_string(),
            },
            ExclusionRule {
                id: "rust-build-output".to_string(),
                pattern: "target/**".to_string(),
                category: "build-cache".to_string(),
                reason: "Cargo build outputs are derived and rebuildable from source.".to_string(),
            },
            ExclusionRule {
                id: "node-dependencies".to_string(),
                pattern: "**/node_modules/**".to_string(),
                category: "dependency-cache".to_string(),
                reason: "Installed third-party frontend packages are external dependencies, not authored project files.".to_string(),
            },
            ExclusionRule {
                id: "pnpm-store".to_string(),
                pattern: "**/.pnpm-store/**".to_string(),
                category: "dependency-cache".to_string(),
                reason: "pnpm content-addressable package store is a local dependency cache.".to_string(),
            },
            ExclusionRule {
                id: "dist-build-output".to_string(),
                pattern: "dist/**".to_string(),
                category: "build-cache".to_string(),
                reason: "A root `dist/` bundle is derived build output.".to_string(),
            },
            ExclusionRule {
                id: "build-output".to_string(),
                pattern: "build/**".to_string(),
                category: "build-cache".to_string(),
                reason: "A root `build/` directory is derived build output.".to_string(),
            },
            ExclusionRule {
                id: "secrets-env-dotfile".to_string(),
                pattern: "**/.env".to_string(),
                category: "secrets".to_string(),
                reason: "Environment secret files are never indexed or associated in the feature registry.".to_string(),
            },
            ExclusionRule {
                id: "secrets-env-variants".to_string(),
                pattern: "**/.env.*".to_string(),
                category: "secrets".to_string(),
                reason: "Environment secret variants are never indexed or associated in the feature registry.".to_string(),
            },
            ExclusionRule {
                id: "secrets-env-suffix".to_string(),
                pattern: "**/*.env".to_string(),
                category: "secrets".to_string(),
                reason: "Host environment files (such as spawn.env) hold secrets and are excluded.".to_string(),
            },
            ExclusionRule {
                id: "secrets-private-keys".to_string(),
                pattern: "**/*.key".to_string(),
                category: "secrets".to_string(),
                reason: "Private key material is never indexed in feature coverage.".to_string(),
            },
            ExclusionRule {
                id: "secrets-pem-certs".to_string(),
                pattern: "**/*.pem".to_string(),
                category: "secrets".to_string(),
                reason: "PEM key/certificate files are excluded from feature coverage.".to_string(),
            },
            ExclusionRule {
                id: "secrets-gpg-encrypted".to_string(),
                pattern: "**/*.gpg".to_string(),
                category: "secrets".to_string(),
                reason: "GPG-encrypted secrets and backup artifacts are excluded from feature coverage.".to_string(),
            },
            ExclusionRule {
                id: "secrets-directory".to_string(),
                pattern: "**/secrets/**".to_string(),
                category: "secrets".to_string(),
                reason: "Dedicated secrets directories are never crawled or indexed.".to_string(),
            },
            ExclusionRule {
                id: "os-ds-store".to_string(),
                pattern: "**/.DS_Store".to_string(),
                category: "editor-temp".to_string(),
                reason: "macOS Finder metadata files are transient local artifacts.".to_string(),
            },
            ExclusionRule {
                id: "editor-swap-files".to_string(),
                pattern: "**/*.swp".to_string(),
                category: "editor-temp".to_string(),
                reason: "Editor swap files are transient local artifacts.".to_string(),
            },
            ExclusionRule {
                id: "editor-swo-files".to_string(),
                pattern: "**/*.swo".to_string(),
                category: "editor-temp".to_string(),
                reason: "Secondary editor swap files are transient local artifacts.".to_string(),
            },
            ExclusionRule {
                id: "editor-backup-tilde".to_string(),
                pattern: "**/*~".to_string(),
                category: "editor-temp".to_string(),
                reason: "Editor tilde backup files are transient local artifacts.".to_string(),
            },
            ExclusionRule {
                id: "rust-backup-files".to_string(),
                pattern: "**/*.rs.bk".to_string(),
                category: "editor-temp".to_string(),
                reason: "Rust formatter backup files (gitignored) are transient local artifacts.".to_string(),
            },
            ExclusionRule {
                id: "cargo-lock-backup".to_string(),
                pattern: "Cargo.lock.bak".to_string(),
                category: "editor-temp".to_string(),
                reason: "Transient Cargo.lock backup file (gitignored) is outside project coverage.".to_string(),
            },
            ExclusionRule {
                id: "transient-logs".to_string(),
                pattern: "**/*.log".to_string(),
                category: "transient".to_string(),
                reason: "Runtime log files are transient diagnostic outputs.".to_string(),
            },
            ExclusionRule {
                id: "transient-tmp".to_string(),
                pattern: "**/*.tmp".to_string(),
                category: "transient".to_string(),
                reason: "Temporary scratch files are outside durable project coverage.".to_string(),
            },
            ExclusionRule {
                id: "transient-part".to_string(),
                pattern: "**/*.part".to_string(),
                category: "transient".to_string(),
                reason: "Partial transfer/download files are transient artifacts.".to_string(),
            },
            ExclusionRule {
                id: "tool-caches".to_string(),
                pattern: "**/.cache/**".to_string(),
                category: "build-cache".to_string(),
                reason: "Tool caches are derived and rebuildable.".to_string(),
            },
            ExclusionRule {
                id: "python-bytecode-cache".to_string(),
                pattern: "**/__pycache__/**".to_string(),
                category: "build-cache".to_string(),
                reason: "Python bytecode caches are derived build artifacts.".to_string(),
            },
            ],
        }
    }

    /// Default disclosed project file-universe boundary for the Spawn
    /// repository: [`Self::default_generic_boundary`] with Spawn's own
    /// build output (`web/dist/**` for the generic `dist/`/`build/`) and its
    /// runtime state (`.spawn/**`, `.claude/**`, `rsi/.gate-owner/**`, the
    /// deployed `.controller` marker), in the order the checked-in registry
    /// discloses them.
    pub fn default_spawn_boundary() -> Self {
        let mut policy = Self::default_generic_boundary("Spawn");
        policy.description = "All tracked project source, tests, docs, configuration, scripts, deploy specs, web assets, and RSI backlogs/scenarios inside the repository root, plus any newly created untracked in-scope files. Derived build caches, VCS internals, third-party installed dependencies, ephemeral agent runtime files, local editor swap files, and secrets/credentials are explicitly excluded and never counted as covered.".to_string();
        policy.included_categories = vec![
            "tracked-source".to_string(),
            "tests".to_string(),
            "docs".to_string(),
            "config".to_string(),
            "assets".to_string(),
            "deploy-and-scripts".to_string(),
            "rsi-scenarios-and-backlogs".to_string(),
            "untracked-in-scope-artifacts".to_string(),
        ];
        policy
            .exclusions
            .retain(|rule| !GENERIC_ONLY_EXCLUSIONS.contains(&rule.id.as_str()));
        let at = policy
            .exclusions
            .iter()
            .position(|rule| rule.id == "pnpm-store")
            .map_or(0, |index| index + 1);
        policy.exclusions.splice(at..at, spawn_exclusions());
        policy
    }
}

/// Spawn-specific exclusion rules [`BoundaryPolicy::default_spawn_boundary`]
/// adds to the generic boundary.
fn spawn_exclusions() -> Vec<ExclusionRule> {
    vec![
        ExclusionRule {
            id: "web-build-output".to_string(),
            pattern: "web/dist/**".to_string(),
            category: "build-cache".to_string(),
            reason: "Compiled frontend bundle is derived build output.".to_string(),
        },
        ExclusionRule {
            id: "spawn-runtime-state".to_string(),
            pattern: ".spawn/**".to_string(),
            category: "runtime-state".to_string(),
            reason: "Ephemeral agent execution markers and exit files are runtime state, not project deliverables.".to_string(),
        },
        ExclusionRule {
            id: "engine-runtime-state".to_string(),
            pattern: ".claude/**".to_string(),
            category: "runtime-state".to_string(),
            reason: "Local coding-engine runtime state and worktrees are excluded from project coverage.".to_string(),
        },
        ExclusionRule {
            id: "rsi-gate-owner-state".to_string(),
            pattern: "rsi/.gate-owner/**".to_string(),
            category: "runtime-state".to_string(),
            reason: "Ephemeral RSI gate owner lease and runtime state (gitignored) are not authored project artifacts.".to_string(),
        },
        ExclusionRule {
            id: "deployed-controller-marker".to_string(),
            pattern: ".controller".to_string(),
            category: "runtime-state".to_string(),
            reason: "Root deploy marker (the 41-byte commit id written by deploy/controller.sh into a deployed controller tree) is runtime state, not an authored project artifact.".to_string(),
        },
    ]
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
    /// or incoming `contains` relation.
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
/// proposition (`"verification": { "check": ..., "invariants": [...] }`).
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
    /// Optional atomic verification specification hoisted from the enclosing
    /// [`FeatureNode`]'s top-level `"verification"` field so existing
    /// exhaustive struct literals remain intact.
    #[serde(skip)]
    pub(crate) verification: Option<FeatureVerificationSpec>,
    /// Root intent clause ids hoisted from the enclosing [`FeatureNode`]'s
    /// top-level `"derives_from"` field (same pattern as `verification`).
    #[serde(skip)]
    pub(crate) derives_from: Vec<String>,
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

    /// Attach or replace this feature node's atomic verification specification.
    #[must_use]
    pub fn with_verification(
        mut self,
        verification: impl Into<Option<FeatureVerificationSpec>>,
    ) -> Self {
        self.provenance.verification = verification.into();
        self
    }

    /// Set or clear this feature node's atomic verification specification.
    pub fn set_verification(&mut self, verification: Option<FeatureVerificationSpec>) {
        self.provenance.verification = verification;
    }

    /// Root intent clause ids this feature derives from (Rule ①).
    pub fn derives_from(&self) -> &[String] {
        &self.provenance.derives_from
    }

    /// Attach or replace the root intent clause ids this feature derives from.
    #[must_use]
    pub fn with_derives_from(mut self, ids: Vec<String>) -> Self {
        self.provenance.derives_from = ids;
        self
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
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FeatureNode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut wire = FeatureNodeOwnedWire::deserialize(deserializer)?;
        wire.provenance.verification = wire.verification;
        wire.provenance.derives_from = wire.derives_from;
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
/// stray `derives_from` is reported; otherwise clauses must be well-formed and
/// unique, every `derives_from` id declared, every non-root feature derived,
/// and every clause covered by at least one feature.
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
/// current project inventory. Kept strictly separate from existing wild files.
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
/// separately and never counted as covered or unassociated.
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
    /// and the feature graph has zero consistency errors.
    pub fn is_clean(&self) -> bool {
        self.unassociated_files.is_empty()
            && self.stale_references.is_empty()
            && self.consistency.is_clean()
    }
}

/// Summary returned after associating an in-scope file with one or more
/// genuine feature nodes.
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

/// Normalize and validate a repository-relative file path.
///
/// Rejects empty strings, absolute paths, drive prefixes, control characters,
/// empty segments (`//`), trailing slashes, and `.` / `..` traversal segments.
pub fn normalize_repo_path(raw: &str) -> Result<String, String> {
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

/// Normalize an inventory path, permitting a trailing `/` for an explicitly
/// collapsed excluded directory sentinel (such as `target/` or `.git/`).
fn normalize_inventory_path(raw: &str) -> Result<(String, bool), String> {
    if let Some(trimmed) = raw.strip_suffix('/') {
        let norm = normalize_repo_path(trimmed)?;
        Ok((format!("{norm}/"), true))
    } else {
        Ok((normalize_repo_path(raw)?, false))
    }
}

/// Pre-compiled [`BoundaryPolicy`] matcher so high-frequency directory walks,
/// registry validation, and coverage scans avoid re-splitting glob patterns on
/// every path.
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
    fn compile(pattern: &'a str) -> Self {
        let is_dir_rule = pattern.ends_with("/**");
        let raw = pattern.trim_end_matches('/');
        if !raw.contains('*') && !raw.contains('?') {
            return Self::Exact(raw);
        }
        if let Some(segment) = raw.strip_prefix("**/").and_then(|s| s.strip_suffix("/**"))
            && !segment.is_empty()
            && !segment.contains('/')
            && !segment.contains('*')
            && !segment.contains('?')
            && segment != "__probe__"
        {
            return Self::AnySegmentDir(segment);
        }
        if is_dir_rule
            && let Some(prefix) = raw.strip_suffix("/**")
            && !prefix.is_empty()
            && !prefix.contains('*')
            && !prefix.contains('?')
            && !prefix.contains("//")
        {
            return Self::DirPrefix(prefix);
        }
        if let Some(base) = raw.strip_prefix("**/")
            && !base.is_empty()
            && !base.contains('/')
        {
            if !base.contains('*') && !base.contains('?') {
                return Self::BasenameExact(base);
            }
            if let Some(prefix) = base.strip_suffix('*')
                && !prefix.contains('*')
                && !prefix.contains('?')
            {
                return Self::BasenamePrefix(prefix);
            }
            if let Some(suffix) = base.strip_prefix('*')
                && !suffix.contains('*')
                && !suffix.contains('?')
            {
                return Self::BasenameSuffix(suffix);
            }
        }
        Self::Glob {
            raw: pattern,
            is_dir_rule,
        }
    }

    fn matches(&self, trimmed: &str) -> bool {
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
            Self::BasenameExact(name) => trimmed.rsplit('/').next().is_some_and(|b| b == name),
            Self::BasenamePrefix(prefix) => trimmed
                .rsplit('/')
                .next()
                .is_some_and(|b| b.starts_with(prefix)),
            Self::BasenameSuffix(suffix) => trimmed
                .rsplit('/')
                .next()
                .is_some_and(|b| b.ends_with(suffix)),
            Self::Glob { raw, .. } => glob_matches(raw, trimmed),
        }
    }

    fn matches_dir(&self, trimmed: &str) -> bool {
        match *self {
            Self::DirPrefix(_) | Self::AnySegmentDir(_) => self.matches(trimmed),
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
            .map(|rule| (rule, CompiledPattern::compile(&rule.pattern)))
            .collect();
        Self { rules }
    }

    /// Return the first explicit [`ExclusionRule`] matching `path`, if any.
    #[must_use]
    pub fn match_exclusion(&self, path: &str) -> Option<&'a ExclusionRule> {
        let trimmed = path.trim_end_matches('/');
        self.rules
            .iter()
            .find_map(|(rule, pat)| pat.matches(trimmed).then_some(*rule))
    }

    /// Return the first explicit whole-subtree directory [`ExclusionRule`]
    /// (a rule whose pattern ends with `/**`) matching `dir_rel`, if any.
    #[must_use]
    pub fn match_directory_exclusion(&self, dir_rel: &str) -> Option<&'a ExclusionRule> {
        let trimmed = dir_rel.trim_end_matches('/');
        self.rules
            .iter()
            .find_map(|(rule, pat)| pat.matches_dir(trimmed).then_some(*rule))
    }
}

/// Return the first explicit [`ExclusionRule`] matching `path`, if any.
pub fn match_exclusion<'a>(policy: &'a BoundaryPolicy, path: &str) -> Option<&'a ExclusionRule> {
    let trimmed = path.trim_end_matches('/');
    policy
        .exclusions
        .iter()
        .find(|rule| glob_matches(&rule.pattern, trimmed))
}

/// Return the first explicit whole-subtree directory [`ExclusionRule`]
/// (a rule whose pattern ends with `/**`) matching `dir_rel`, if any.
///
/// Filesystem walkers use this to collapse excluded subtrees (such as `.git/`,
/// `target/`, `node_modules/`, `secrets/`, or `rsi/.gate-owner/`) without ever
/// calling `read_dir` inside them.
pub fn match_directory_exclusion<'a>(
    policy: &'a BoundaryPolicy,
    dir_rel: &str,
) -> Option<&'a ExclusionRule> {
    let trimmed = dir_rel.trim_end_matches('/');
    let probe = format!("{trimmed}/__probe__");
    policy.exclusions.iter().find(|rule| {
        rule.pattern.ends_with("/**")
            && (glob_matches(&rule.pattern, trimmed) || glob_matches(&rule.pattern, &probe))
    })
}

struct Segments<'a> {
    stack: [&'a str; 32],
    len: usize,
    heap: Vec<&'a str>,
}

impl<'a> Segments<'a> {
    /// Split `/`-separated segments into a stack buffer on the common path,
    /// spilling into heap storage only when depth exceeds 32 components.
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

/// Pure glob matcher over `/`-separated relative paths supporting `*`, `?`,
/// and `**` (zero or more segments).
///
/// Patterns ending in `/**` also match the directory itself (e.g., `target/**`
/// matches `target`, `target/`, and `target/debug/app`).
pub(crate) fn glob_matches(pattern: &str, path: &str) -> bool {
    let pattern = pattern.trim_end_matches('/');
    let path = path.trim_end_matches('/');
    if let Some(prefix) = pattern.strip_suffix("/**")
        && glob_matches(prefix, path)
    {
        return true;
    }
    let rule_parts = Segments::from_split(pattern);
    let candidate_parts = Segments::from_split(path);
    match_segments(rule_parts.as_slice(), candidate_parts.as_slice())
}

fn match_segments(pat: &[&str], path: &[&str]) -> bool {
    match (pat.first(), path.first()) {
        (None, None) => true,
        (Some(&"**"), _) => {
            // `**` matches zero segments or consumes one path segment.
            match_segments(&pat[1..], path) || (!path.is_empty() && match_segments(pat, &path[1..]))
        }
        (None, Some(_)) | (Some(_), None) => false,
        (Some(p), Some(s)) => segment_matches(p, s) && match_segments(&pat[1..], &path[1..]),
    }
}

fn wildcard_match<T: PartialEq>(p: &[T], t: &[T], star: &T, qmark: &T) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == *qmark || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == *star {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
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

/// Validate a [`FeatureRegistry`] for structural consistency: duplicate IDs,
/// invalid or excluded file paths, dangling parents/relations, self-links,
/// cycles in `parent` / `depends_on` / `contains`, and orphan features.
pub fn validate_registry(registry: &FeatureRegistry) -> ConsistencyReport {
    let compiled = CompiledBoundary::new(&registry.boundary);
    validate_registry_with(registry, &compiled)
}

fn validate_registry_with(
    registry: &FeatureRegistry,
    boundary: &CompiledBoundary<'_>,
) -> ConsistencyReport {
    let mut report = ConsistencyReport::default();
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

    // Root-reachability orphan check: a non-root feature (capability, slice,
    // subsystem) is an orphan unless it is reachable from at least one valid
    // root node (`domain`, `initiative`, `research-initiative`) via valid
    // `parent` or `contains` hierarchy edges. This catches direct orphans,
    // children of orphans, dangling/self-parent orphans, and isolated cycles.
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

    detect_cycles(
        "parent",
        &known_ids,
        &parent_edges,
        &mut report.cycle_errors,
    );
    detect_cycles(
        "depends_on",
        &known_ids,
        &depends_edges,
        &mut report.cycle_errors,
    );
    detect_cycles(
        "contains",
        &known_ids,
        &contains_edges,
        &mut report.cycle_errors,
    );

    sort_and_dedup(&mut report.orphan_features);
    sort_and_dedup(&mut report.dangling_relations);
    sort_and_dedup(&mut report.self_links);
    sort_and_dedup(&mut report.cycle_errors);
    sort_and_dedup(&mut report.invalid_paths);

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
/// like a repository-relative file path (rather than a URL, free-form command,
/// or non-path identifier).
///
/// `provenance.commits` (git SHAs) and other non-path provenance fields are
/// never passed to this check.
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
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for raw_path in &feature.files {
        match normalize_repo_path(raw_path) {
            Ok(norm) => {
                if !seen.insert(norm.clone()) {
                    report
                        .invalid_paths
                        .push(format!("{}: duplicate file path {norm:?}", feature.id));
                }
                if let Some(rule) = boundary.match_exclusion(&norm) {
                    report.invalid_paths.push(format!(
                        "{}: file {norm:?} matches exclusion rule {:?} ({})",
                        feature.id, rule.id, rule.reason
                    ));
                }
            }
            Err(err) => {
                report.invalid_paths.push(format!(
                    "{}: invalid file path {raw_path:?}: {err}",
                    feature.id
                ));
            }
        }
    }

    for (field, entries) in [
        ("artifacts", &feature.provenance.artifacts),
        ("tests", &feature.provenance.tests),
    ] {
        for raw_path in entries {
            if !looks_like_repo_path(raw_path) {
                continue;
            }
            match normalize_repo_path(raw_path) {
                Ok(norm) => {
                    if let Some(rule) = boundary.match_exclusion(&norm) {
                        report.invalid_paths.push(format!(
                            "{}: provenance.{field} path {norm:?} matches exclusion rule {:?} ({})",
                            feature.id, rule.id, rule.reason
                        ));
                    }
                }
                Err(err) => {
                    report.invalid_paths.push(format!(
                        "{}: invalid provenance.{field} path {raw_path:?}: {err}",
                        feature.id
                    ));
                }
            }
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
    // 0 = unvisited, 1 = visiting (on stack), 2 = done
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

/// Run a complete, deterministic coverage and consistency scan comparing a
/// [`FeatureRegistry`] against an observed project file inventory.
///
/// Guarantees:
/// - Explicitly excluded files are reported in `excluded_files` and are NEVER
///   counted in `counts.in_scope` or `counts.covered`, and NEVER listed in
///   `unassociated_files`.
/// - Existing in-scope files with zero associations are listed in
///   `unassociated_files` (wild files / "野文件") with reason, evidence, and
///   suggested feature nodes.
/// - Registry references to non-existent files are reported separately in
///   `stale_references` with rename candidates.
/// - `bidirectional_index` exposes both `feature_to_files` and
///   `file_to_features` for true many-to-many associations.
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

    let unassociated_files =
        collect_wild_files(&in_scope_map, &file_to_features, &feature_to_files);
    let unassociated_paths: BTreeSet<&str> =
        unassociated_files.iter().map(|f| f.path.as_str()).collect();
    let stale_references: Vec<StaleFileReference> = stale_map
        .into_iter()
        .map(|(stale_path, referencing)| StaleFileReference {
            rename_candidates: find_rename_candidates(
                &stale_path,
                &in_scope_map,
                &unassociated_paths,
            ),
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
        + consistency.cycle_errors.len();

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
    let mut feature_to_files: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut file_to_features: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut stale_map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for feature in &registry.features {
        let files_set = feature_to_files.entry(feature.id.clone()).or_default();
        for raw_path in &feature.files {
            let Ok(norm) = normalize_repo_path(raw_path) else {
                continue;
            };
            if boundary.match_exclusion(&norm).is_some() {
                continue;
            }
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

        // Stale-check repo-relative path entries in `provenance.artifacts` and
        // `provenance.tests` without ever counting provenance links as file
        // coverage in `bidirectional_index` (and never treating `provenance.commits`
        // SHAs as file paths).
        for raw_path in feature
            .provenance
            .artifacts
            .iter()
            .chain(feature.provenance.tests.iter())
        {
            if !looks_like_repo_path(raw_path) {
                continue;
            }
            let Ok(norm) = normalize_repo_path(raw_path) else {
                continue;
            };
            if boundary.match_exclusion(&norm).is_some() {
                continue;
            }
            if !in_scope_map.contains_key(&norm) {
                stale_map
                    .entry(norm)
                    .or_default()
                    .insert(feature.id.clone());
            }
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
    for (path, entry) in in_scope_map {
        if file_to_features.contains_key(path) {
            continue;
        }
        let reason = if entry.tracked {
            "In-scope git-tracked file has no feature association in the registry".to_string()
        } else {
            "In-scope untracked file exists on disk with no feature association in the registry"
                .to_string()
        };
        let top_dir = path
            .split('/')
            .next()
            .filter(|_| path.contains('/'))
            .unwrap_or("(repo-root)");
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
            suggested_features: suggest_features_for_path(path, feature_to_files),
        });
    }
    unassociated_files
}

/// Associate an existing in-scope file with one or more genuine feature nodes
/// in `registry` (many-to-many supported).
///
/// Refuses invalid paths, traversal paths, explicitly excluded/secret paths,
/// files absent from `inventory`, empty feature lists, and unknown feature IDs.
/// Never touches or deletes files on disk.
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

fn suggest_features_for_path(
    path: &str,
    feature_to_files: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<String> {
    let target_dir_parts: Vec<&str> = path.split('/').collect();
    let target_dir = if target_dir_parts.len() > 1 {
        &target_dir_parts[..target_dir_parts.len() - 1]
    } else {
        &[][..]
    };

    let mut scores: Vec<(usize, usize, &str)> = Vec::new();
    for (feature_id, files) in feature_to_files {
        let mut best_prefix = 0usize;
        let mut dir_matches = 0usize;
        for file in files {
            let parts: Vec<&str> = file.split('/').collect();
            let file_dir = if parts.len() > 1 {
                &parts[..parts.len() - 1]
            } else {
                &[][..]
            };
            let shared = target_dir
                .iter()
                .zip(file_dir.iter())
                .take_while(|(a, b)| a == b)
                .count();
            if shared > best_prefix {
                best_prefix = shared;
            }
            if shared > 0 && shared == target_dir.len() {
                dir_matches += 1;
            }
        }
        if best_prefix > 0 {
            scores.push((best_prefix, dir_matches, feature_id.as_str()));
        }
    }

    scores.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(b.2))
    });
    scores
        .into_iter()
        .take(5)
        .map(|(_, _, fid)| fid.to_string())
        .collect()
}

fn find_rename_candidates(
    stale_path: &str,
    in_scope_map: &BTreeMap<String, InventoryEntry>,
    unassociated_paths: &BTreeSet<&str>,
) -> Vec<String> {
    let stale_name = stale_path.rsplit('/').next().unwrap_or(stale_path);
    let stale_dir = stale_path.rsplit_once('/').map_or("", |(d, _)| d);
    let stale_stem = stale_name.split('.').next().unwrap_or(stale_name);

    let mut scored: Vec<(u8, &str)> = Vec::new();
    for candidate in in_scope_map.keys() {
        let cand_name = candidate.rsplit('/').next().unwrap_or(candidate.as_str());
        let cand_dir = candidate.rsplit_once('/').map_or("", |(d, _)| d);
        let cand_stem = cand_name.split('.').next().unwrap_or(cand_name);
        let is_unassociated = unassociated_paths.contains(candidate.as_str());

        let score = if cand_name == stale_name {
            if is_unassociated { 4 } else { 3 }
        } else if !stale_dir.is_empty() && cand_dir == stale_dir && cand_stem == stale_stem {
            if is_unassociated { 3 } else { 2 }
        } else {
            u8::from(is_unassociated && !stale_dir.is_empty() && cand_dir == stale_dir)
        };
        if score > 0 {
            scored.push((score, candidate.as_str()));
        }
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    scored
        .into_iter()
        .take(5)
        .map(|(_, path)| path.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        BoundaryPolicy, CompiledBoundary, ExclusionRule, FeatureCheck, FeatureNode,
        FeatureRegistry, FeatureVerificationSpec, IntentClause, glob_matches, intent_problems,
        match_directory_exclusion, match_exclusion,
    };

    #[test]
    fn glob_matches_ascii_unicode_and_deep_paths() {
        assert!(glob_matches("target/**", "target"));
        assert!(glob_matches("target/**", "target/debug/app"));
        assert!(glob_matches("**/*.rs", "a/b/c/lib.rs"));
        assert!(!glob_matches("**/*.rs", "a/b/c/lib.ts"));
        assert!(glob_matches("src/file_?.rs", "src/file_a.rs"));
        assert!(!glob_matches("src/file_?.rs", "src/file_ab.rs"));
        // Single-char Unicode wildcard semantics preserved on fallback.
        assert!(glob_matches("docs/?/readme.md", "docs/中/readme.md"));
        assert!(!glob_matches("docs/?/readme.md", "docs/中文/readme.md"));
        // Exceeds stack segment buffer (> 32 segments).
        let deep = (0..40).map(|_| "d").collect::<Vec<_>>().join("/");
        let deep_file = format!("{deep}/leaf.txt");
        assert!(glob_matches("**/leaf.txt", &deep_file));
    }

    #[test]
    fn compiled_boundary_matches_glob_for_all_rule_shapes() {
        let patterns = [
            ".git/**",
            "target/**",
            "**/node_modules/**",
            "**/.pnpm-store/**",
            "web/dist/**",
            ".spawn/**",
            ".claude/**",
            "rsi/.gate-owner/**",
            ".controller",
            "**/.env",
            "**/.env.*",
            "**/*.env",
            "**/*.key",
            "**/*.pem",
            "**/*.gpg",
            "**/secrets/**",
            "**/.DS_Store",
            "**/*.swp",
            "**/*.swo",
            "**/*~",
            "**/*.rs.bk",
            "Cargo.lock.bak",
            "**/*.log",
            "**/*.tmp",
            "**/*.part",
            "**/.cache/**",
            "**/__pycache__/**",
            "docs/*/secret/**",
            "crates/foo_?.rs",
            "**/*中*",
        ];
        let policy = BoundaryPolicy {
            project_name: "test".to_string(),
            description: "parity check".to_string(),
            included_categories: Vec::new(),
            exclusions: patterns
                .iter()
                .enumerate()
                .map(|(idx, pat)| ExclusionRule {
                    id: format!("rule-{idx}"),
                    pattern: (*pat).to_string(),
                    category: "test".to_string(),
                    reason: "parity check".to_string(),
                })
                .collect(),
        };
        let compiled = CompiledBoundary::new(&policy);

        let paths = [
            ".git",
            ".git/config",
            ".github/workflows/ci.yml",
            "target",
            "target/debug/spawn",
            "target2/file.rs",
            "web/node_modules",
            "web/node_modules/pkg/index.js",
            "web/node_modules_bak/index.js",
            "web/dist/assets/main.js",
            "web/dist2/main.js",
            ".controller",
            "sub/.controller",
            ".env",
            "crates/.env",
            "crates/.env.local",
            "crates/prod.env",
            "keys/dev.pem",
            "src/lib.rs.bk",
            "Cargo.lock",
            "Cargo.lock.bak",
            "sub/Cargo.lock.bak",
            "a/secrets/token",
            "secrets_other/token",
            "docs/sub/secret",
            "docs/sub/secret/file",
            "crates/foo_a.rs",
            "crates/foo_ab.rs",
            "notes/测试中.md",
            "notes/abc.md",
        ];
        for path in paths {
            let expected = match_exclusion(&policy, path).map(|r| &r.id);
            let actual = compiled.match_exclusion(path).map(|r| &r.id);
            assert_eq!(actual, expected, "match_exclusion parity failed for {path}");

            let expected_dir = match_directory_exclusion(&policy, path).map(|r| &r.id);
            let actual_dir = compiled.match_directory_exclusion(path).map(|r| &r.id);
            assert_eq!(
                actual_dir, expected_dir,
                "match_directory_exclusion parity failed for {path}"
            );
        }
    }

    #[test]
    fn verification_spec_roundtrip_hoisting_and_unknown_field_rejection() {
        let roundtrip = |raw: &str, check: FeatureCheck, inv: &[&str]| {
            let parsed: FeatureVerificationSpec = serde_json::from_str(raw).expect("parse");
            assert_eq!(parsed.check, check);
            assert_eq!(parsed.invariants, inv);
            let encoded = serde_json::to_value(&parsed).expect("encode");
            assert_eq!(encoded.get("invariants").is_none(), inv.is_empty());
            let decoded: FeatureVerificationSpec = serde_json::from_value(encoded).expect("decode");
            assert_eq!(decoded, parsed);
            parsed
        };
        roundtrip(
            r#"{"check":{"kind":"scenario","name":"check-features"},"invariants":["leases_respected"]}"#,
            FeatureCheck::Scenario {
                name: "check-features".into(),
            },
            &["leases_respected"],
        );
        roundtrip(
            r#"{"check":{"kind":"check","name":"clippy"}}"#,
            FeatureCheck::Check {
                name: "clippy".into(),
            },
            &[],
        );
        roundtrip(
            r#"{"check":{"kind":"test","command":"cargo test -p spawn-core"}}"#,
            FeatureCheck::Test {
                command: "cargo test -p spawn-core".into(),
            },
            &[],
        );
        let review = roundtrip(
            r#"{"check":{"kind":"review"}}"#,
            FeatureCheck::Review {},
            &[],
        );
        for bogus in [
            r#"{"check":{"kind":"review"},"extra":1}"#,
            r#"{"check":{"kind":"review","extra":1}}"#,
            r#"{"check":{"kind":"scenario","name":"x","extra":true}}"#,
            r#"{"check":{"kind":"test","name":"wrong-field"}}"#,
            r#"{"check":{"kind":"bogus"}}"#,
        ] {
            assert!(
                serde_json::from_str::<FeatureVerificationSpec>(bogus).is_err(),
                "{bogus}"
            );
        }
        let plain: FeatureNode = serde_json::from_str(
            r#"{"id":"cap-demo","title":"Demo","kind":"capability","summary":"Demo"}"#,
        )
        .expect("plain");
        assert_eq!(plain.verification(), None);
        assert!(
            serde_json::to_value(&plain)
                .expect("json")
                .get("verification")
                .is_none()
        );
        let with_spec = plain.clone().with_verification(review);
        let spec_json = serde_json::to_value(&with_spec).expect("verified json");
        assert!(
            spec_json.get("verification").is_some()
                && spec_json["provenance"].get("verification").is_none()
        );
        let mut decoded: FeatureNode = serde_json::from_value(spec_json).expect("decode node");
        assert_eq!(decoded, with_spec);
        decoded.set_verification(None);
        assert_eq!(decoded, plain);
    }

    fn intent_registry(
        intent: &[(&str, &str)],
        features: &[(&str, &str, &[&str])],
    ) -> FeatureRegistry {
        let features = features
            .iter()
            .map(|(id, kind, derives)| {
                let raw = format!(r#"{{"id":"{id}","title":"T","kind":"{kind}","summary":"S"}}"#);
                serde_json::from_str::<FeatureNode>(&raw)
                    .expect("node")
                    .with_derives_from(derives.iter().map(|d| (*d).to_string()).collect())
            })
            .collect();
        let intent = intent
            .iter()
            .map(|(id, statement)| IntentClause {
                id: (*id).into(),
                statement: (*statement).into(),
                ..IntentClause::default()
            })
            .collect();
        FeatureRegistry {
            schema_version: 1,
            initiative_id: "t".into(),
            boundary: BoundaryPolicy::default_spawn_boundary(),
            features,
            intent,
        }
    }

    #[test]
    fn intent_problems_enforce_rule_one_bidirectionally() {
        let has = |reg: &FeatureRegistry, needle: &str| {
            let problems = intent_problems(reg);
            assert!(
                problems.iter().any(|p| p.contains(needle)),
                "{needle}: {problems:?}"
            );
        };
        // Backwards-compatible: no intent and no derives_from is clean.
        let legacy = intent_registry(&[], &[("dom", "domain", &[]), ("cap", "capability", &[])]);
        assert!(intent_problems(&legacy).is_empty());
        has(
            &intent_registry(&[], &[("cap", "capability", &["i1"])]),
            "declares no `intent`",
        );
        // Valid mapping: root may omit derives_from; every capability and clause linked.
        let ok = intent_registry(
            &[("i1", "one"), ("i2", "two")],
            &[
                ("dom", "domain", &[]),
                ("a", "capability", &["i1"]),
                ("b", "slice", &["i2", "i1"]),
            ],
        );
        assert!(
            intent_problems(&ok).is_empty(),
            "{:?}",
            intent_problems(&ok)
        );
        has(
            &intent_registry(
                &[("i1", "one"), ("i2", "two")],
                &[("a", "capability", &["i1"])],
            ),
            "`i2` is not derived",
        );
        has(
            &intent_registry(
                &[("i1", "one")],
                &[("a", "capability", &["i1"]), ("b", "capability", &[])],
            ),
            "`b` is orphaned",
        );
        has(
            &intent_registry(&[("i1", "one")], &[("a", "capability", &["i1", "ghost"])]),
            "undeclared intent `ghost`",
        );
        has(
            &intent_registry(
                &[("i1", "one"), ("i1", "dup")],
                &[("a", "capability", &["i1"])],
            ),
            "more than once",
        );
        has(
            &intent_registry(&[("i1", " ")], &[("a", "capability", &["i1"])]),
            "non-empty id and statement",
        );
        has(
            &intent_registry(
                &[(" ", "x"), ("i1", "one")],
                &[("a", "capability", &["i1", " "])],
            ),
            "non-empty id and statement",
        );
    }

    #[test]
    fn intent_and_derives_from_roundtrip_omitting_empty_fields() {
        let legacy = intent_registry(&[], &[("a", "capability", &[])]);
        let json = serde_json::to_value(&legacy).expect("json");
        assert!(json.get("intent").is_none() && json["features"][0].get("derives_from").is_none());
        let mut reg = intent_registry(&[("i1", "one")], &[("a", "capability", &["i1"])]);
        reg.intent[0].counterexamples = vec!["never".into()];
        let json = serde_json::to_value(&reg).expect("json");
        assert_eq!(
            json["features"][0]["derives_from"],
            serde_json::json!(["i1"])
        );
        assert!(
            json["features"][0]["provenance"]
                .get("derives_from")
                .is_none()
        );
        assert!(json["intent"][0].get("examples").is_none());
        assert_eq!(
            json["intent"][0]["counterexamples"],
            serde_json::json!(["never"])
        );
        let decoded: FeatureRegistry = serde_json::from_value(json).expect("decode");
        assert_eq!(decoded, reg);
        assert!(
            serde_json::from_str::<IntentClause>(r#"{"id":"i","statement":"s","bogus":1}"#)
                .is_err()
        );
    }
}
