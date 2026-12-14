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
