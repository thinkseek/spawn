//! `POST /node/v1/spec` (section 3.3): what a node is and holds. The
//! gateway hashes the body bytes itself ([`spec_sha256`]); it never takes
//! the node's word for `spec_sha256`.

use serde::{Deserialize, Serialize};

use super::codec::sha256_hex;
use super::json::{self, OrderedMap};
use super::{Error, Limit, VERSION};

/// What a node holds (`spec.holds`), what a job requires
/// (`grant.requires`) and what an answer says to sync (`need_sync`).
/// Absent keys are not written.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holds {
    /// `tree_sha256_v1` of the cargo registry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<String>,
    /// SHA-256 of the controller's web lockfile (`web/package-lock.json` with
    /// precedence, else `web/pnpm-lock.yaml`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_lock: Option<String>,
    /// The `channel` of `rust-toolchain.toml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolchain: Option<String>,
    /// The gate's PostgreSQL major version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pg: Option<String>,
    /// The node's CPU architecture in the `std::env::consts::ARCH` grammar
    /// (`x86_64`, `aarch64`, …). A gate controller packs one concrete
    /// `bin/spawn-gate` for one architecture; the queue's
    /// `requires <@ holds` placement rule admits only nodes advertising
    /// the matching value. Absent on older agents, which then do not
    /// admit arch-constrained gate jobs (fail closed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    /// The node's operating system in the `std::env::consts::OS` grammar
    /// (`linux`, `macos`, …), matched against the packaged gate binary's
    /// format (ELF → `linux`, Mach-O → `macos`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
}

impl Holds {
    fn pairs(&self) -> [(&'static str, Option<&str>); 6] {
        [
            ("registry", self.registry.as_deref()),
            ("web_lock", self.web_lock.as_deref()),
            ("toolchain", self.toolchain.as_deref()),
            ("pg", self.pg.as_deref()),
            ("arch", self.arch.as_deref()),
            ("os", self.os.as_deref()),
        ]
    }

    /// `requires <@ holds`: every key `requires` names, `self` holds at
    /// exactly that value (section 3.4 rule 3).
    pub fn satisfies(&self, requires: &Self) -> bool {
        self.pairs()
            .into_iter()
            .zip(requires.pairs())
            .all(|((_, held), (_, wanted))| wanted.is_none() || held == wanted)
    }

    /// True when no hold key is set.
    pub fn is_empty(&self) -> bool {
        self.pairs().iter().all(|(_, value)| value.is_none())
    }
}

/// `resources_total`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resources {
    /// CPU cores.
    pub cores: u64,
    /// Memory in MiB.
    pub mem_mb: u64,
    /// Disk space in MiB.
    pub disk_mb: u64,
}

/// A spec body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeSpec {
    /// Protocol version.
    pub v: u64,
    /// Node name.
    pub name: String,
    /// Cell identifier.
    pub cell_id: String,
    /// Scheduling labels.
    pub labels: Vec<String>,
    /// Total hardware resources.
    pub resources_total: Resources,
    /// Pool name → total slots, in the node's order.
    pub capacities_total: OrderedMap<u64>,
    /// Tmpfs budget in MiB.
    pub tmpfs_budget_mb: u64,
    /// Cached environment digests and tool versions.
    pub holds: Holds,
    /// Reported component versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub versions: Option<OrderedMap<String>>,
}

impl NodeSpec {
    /// A received spec body: within 64 KB, strict JSON, version 1.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > Limit::Spec.bytes() {
            return Err(Error::TooLarge {
                limit: Limit::Spec,
                size: bytes.len(),
            });
        }
        let spec: Self = json::parse(bytes)?;
        spec.validate()?;
        Ok(spec)
    }

    /// Validate version and required non-empty fields.
    pub fn validate(&self) -> Result<(), Error> {
        if self.v != VERSION {
            return Err(Error::Body("v"));
        }
        if self.name.is_empty() || self.cell_id.is_empty() {
            return Err(Error::Body("name"));
        }
        Ok(())
    }

    /// The holds placement actually enforces: the explicit [`NodeSpec::holds`]
    /// map wins for every key; for the platform keys `os`/`arch`, a default
    /// `spawn-node` worker publishes its platform only in [`NodeSpec::labels`]
    /// (`["linux","x86_64"]`, `["linux","aarch64"]`, `["darwin","aarch64"]`),
    /// so the normalized value is derived from the labels when the hold is
    /// absent. Synonyms normalize (`darwin`/`macos` → `macos`; `amd64` →
    /// `x86_64`; `arm64` → `aarch64`); a missing or conflicting label family
    /// leaves the key `None`, which fails closed against a platform-constrained
    /// requirement. This is the exact Rust mirror of the SQL helper
    /// `spawn_node_effective_holds(p_spec jsonb)` in
    /// `crates/spawn-postgres/sql/schema.sql`; keep the two derivations in
    /// lockstep (the PG integration tests pin both).
    pub fn effective_holds(&self) -> Holds {
        let mut holds = self.holds.clone();
        if holds.os.is_none() {
            holds.os = platform_os_from_labels(&self.labels);
        }
        if holds.arch.is_none() {
            holds.arch = platform_arch_from_labels(&self.labels);
        }
        holds
    }

    /// The bytes a node sends.
    pub fn to_bytes(&self) -> Vec<u8> {
        json::to_vec(self)
    }
}

/// Normalize the OS labels a default spawn-node publishes into the
/// `std::env::consts::OS` grammar the packaged gate's `requires.os` uses.
/// `None` when no OS family is labeled or both families are (conflict).
fn platform_os_from_labels(labels: &[String]) -> Option<String> {
    let linux = labels.iter().any(|label| label == "linux");
    let macos = labels
        .iter()
        .any(|label| label == "darwin" || label == "macos");
    match (linux, macos) {
        (true, false) => Some("linux".to_string()),
        (false, true) => Some("macos".to_string()),
        _ => None,
    }
}

/// Normalize the architecture labels a default spawn-node publishes into the
/// `std::env::consts::ARCH` grammar the packaged gate's `requires.arch` uses.
/// `None` when no architecture family is labeled or both families are
/// (conflict).
fn platform_arch_from_labels(labels: &[String]) -> Option<String> {
    let x86_64 = labels
        .iter()
        .any(|label| label == "x86_64" || label == "amd64");
    let aarch64 = labels
        .iter()
        .any(|label| label == "aarch64" || label == "arm64");
    match (x86_64, aarch64) {
        (true, false) => Some("x86_64".to_string()),
        (false, true) => Some("aarch64".to_string()),
        _ => None,
    }
}

/// The spec's SHA-256: over the body bytes as received.
pub fn spec_sha256(body: &[u8]) -> String {
    sha256_hex(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_is_contained_in_holds_key_by_key() {
        let holds = Holds {
            registry: Some("r".into()),
            pg: Some("16".into()),
            ..Holds::default()
        };
        assert!(holds.satisfies(&Holds::default()));
        assert!(holds.satisfies(&Holds {
            pg: Some("16".into()),
            ..Holds::default()
        }));
        assert!(!holds.satisfies(&Holds {
            pg: Some("17".into()),
            ..Holds::default()
        }));
        assert!(!holds.satisfies(&Holds {
            web_lock: Some("w".into()),
            ..Holds::default()
        }));
        assert!(Holds::default().is_empty());
        assert_eq!(json::to_vec(&Holds::default()), b"{}");
    }

    #[test]
    fn platform_holds_match_the_packed_gate_requirements() {
        let node = Holds {
            arch: Some("x86_64".into()),
            os: Some("linux".into()),
            ..Holds::default()
        };
        let wanted = Holds {
            arch: Some("x86_64".into()),
            os: Some("linux".into()),
            ..Holds::default()
        };
        assert!(node.satisfies(&wanted));
        // A different architecture is a value mismatch, not a missing key.
        let arm = Holds {
            arch: Some("aarch64".into()),
            os: Some("linux".into()),
            ..Holds::default()
        };
        assert!(!arm.satisfies(&wanted));
        // An older agent that never advertised a platform holds no arch/os.
        assert!(!Holds::default().satisfies(&wanted));
        // The serialized shape is exactly the JSONB the SQL containment
        // (`requires <@ spec->'holds'`) compares.
        let value = serde_json::to_value(&node).unwrap();
        assert_eq!(value["arch"], "x86_64");
        assert_eq!(value["os"], "linux");
    }

    fn label_spec(labels: &[&str], holds: Holds) -> NodeSpec {
        NodeSpec {
            v: VERSION,
            name: "node".into(),
            cell_id: "cell".into(),
            labels: labels.iter().map(|s| (*s).to_string()).collect(),
            resources_total: Resources {
                cores: 1,
                mem_mb: 1,
                disk_mb: 1,
            },
            capacities_total: OrderedMap::default(),
            tmpfs_budget_mb: 0,
            holds,
            versions: None,
        }
    }

    #[test]
    fn effective_holds_derives_platform_from_labels_like_the_sql_helper() {
        let cases: &[(&[&str], Option<&str>, Option<&str>)] = &[
            // labels, expected os, expected arch
            (&["linux", "x86_64"], Some("linux"), Some("x86_64")),
            (&["linux", "amd64"], Some("linux"), Some("x86_64")),
            (&["linux", "aarch64"], Some("linux"), Some("aarch64")),
            (&["linux", "arm64"], Some("linux"), Some("aarch64")),
            (&["darwin", "aarch64"], Some("macos"), Some("aarch64")),
            (&["macos", "arm64"], Some("macos"), Some("aarch64")),
            // Conflicting families fail closed (key omitted).
            (&["macos", "arm64", "amd64"], Some("macos"), None),
            (&["linux", "x86_64", "aarch64"], Some("linux"), None),
            (&["linux", "darwin", "x86_64"], None, Some("x86_64")),
            // No platform labels: nothing derived.
            (&[], None, None),
            (&["registry-r1"], None, None),
        ];
        for (labels, want_os, want_arch) in cases {
            let effective = label_spec(labels, Holds::default()).effective_holds();
            assert_eq!(
                effective.os.as_deref(),
                *want_os,
                "os derivation mismatch for labels {labels:?}"
            );
            assert_eq!(
                effective.arch.as_deref(),
                *want_arch,
                "arch derivation mismatch for labels {labels:?}"
            );
        }
    }

    #[test]
    fn effective_holds_explicit_platform_keys_win_over_labels() {
        let spec = label_spec(
            &["linux", "x86_64"],
            Holds {
                os: Some("windows".into()),
                arch: Some("arm64".into()),
                pg: Some("17".into()),
                ..Holds::default()
            },
        );
        let effective = spec.effective_holds();
        assert_eq!(effective.os.as_deref(), Some("windows"));
        // An explicit non-canonical arch value is preserved verbatim (the SQL
        // helper only fills absent keys; it never rewrites explicit ones).
        assert_eq!(effective.arch.as_deref(), Some("arm64"));
        assert_eq!(effective.pg.as_deref(), Some("17"));
        // Explicit null-ish/unknown values also win: only `None` (key absent
        // in the Rust struct) triggers derivation.
        let holds = Holds {
            os: Some(String::new()),
            ..Holds::default()
        };
        let effective = label_spec(&["linux"], holds).effective_holds();
        assert_eq!(effective.os.as_deref(), Some(""));
    }

    #[test]
    fn effective_holds_feeds_the_packed_gate_match() {
        // The default spawn-node shape: platform only in labels, plus the
        // environment holds the gate also checks.
        let spec = label_spec(
            &["linux", "x86_64"],
            Holds {
                pg: Some("17".into()),
                toolchain: Some("1.95.0".into()),
                ..Holds::default()
            },
        );
        let effective = spec.effective_holds();
        let gate = Holds {
            os: Some("linux".into()),
            arch: Some("x86_64".into()),
            ..Holds::default()
        };
        assert!(effective.satisfies(&gate));
        let arm_gate = Holds {
            os: Some("linux".into()),
            arch: Some("aarch64".into()),
            ..Holds::default()
        };
        assert!(!effective.satisfies(&arm_gate));
        // Without the label-derived keys the raw holds would fail the match.
        assert!(!spec.holds.satisfies(&gate));
    }
}
