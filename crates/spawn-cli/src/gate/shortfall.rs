//! What fell short before a gate ([`Shortfall`]), and why the gate may not
//! run ([`RoomFailure`]).

/// A wait in one line: tenths of a second under a minute, tenths of a minute
/// from there.
pub(crate) fn spoken_ms(ms: u64) -> String {
    if ms >= 60_000 {
        format!("{}.{} min", ms / 60_000, (ms % 60_000) / 6_000)
    } else {
        format!("{}.{} s", ms / 1000, (ms % 1000) / 100)
    }
}

/// What fell short before a gate: the check, what it measured, and the
/// threshold it measured against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Shortfall {
    /// Free KiB in the gate's TMPDIR under SPAWN_GATE_MIN_FREE_GB (GiB).
    Disk {
        free_kb: u64,
        min_gb: u64,
        tmpdir: String,
    },
    /// Available MiB under SPAWN_GATE_MIN_FREE_MEMORY_MB.
    Memory { available_mb: u64, min_mb: u64 },
    /// The test database failed a probe: the server (host:port/database or
    /// the socket directory, never the password), the probe and its error.
    Database {
        server: String,
        probe: String,
        error: String,
    },
    /// A scenario run waited for one of the host's slots (scripts/rsi/gate.sh
    /// "Host scenario slots") past its own bound: the wait and the budget it
    /// waited against. A shortfall of the host's capacity, like the others:
    /// not a verdict on the work, judged again later.
    Slot { waited_ms: u64, budget: u64 },
}

impl Shortfall {
    /// The check's name in the record: `disk`, `memory`, `database` or
    /// `host scenario slot`.
    pub(crate) fn check(&self) -> &'static str {
        match self {
            Self::Disk { .. } => "disk",
            Self::Memory { .. } => "memory",
            Self::Database { .. } => "database",
            Self::Slot { .. } => "host scenario slot",
        }
    }

    /// What the check measured: free KiB, available MiB, the error, or the
    /// wait in milliseconds.
    pub(crate) fn measured(&self) -> serde_json::Value {
        match self {
            Self::Disk { free_kb, .. } => (*free_kb).into(),
            Self::Memory { available_mb, .. } => (*available_mb).into(),
            Self::Database { error, .. } => error.as_str().into(),
            Self::Slot { waited_ms, .. } => (*waited_ms).into(),
        }
    }

    /// What it measured against: the floor in KiB, the floor in MiB, the
    /// probe it failed, or the host's scenario budget.
    pub(crate) fn threshold(&self) -> serde_json::Value {
        match self {
            Self::Disk { min_gb, .. } => min_gb.saturating_mul(1_048_576).into(),
            Self::Memory { min_mb, .. } => (*min_mb).into(),
            Self::Database { probe, .. } => probe.as_str().into(),
            Self::Slot { budget, .. } => (*budget).into(),
        }
    }

    /// The measure against its threshold, in one line for the log.
    pub(crate) fn line(&self) -> String {
        match self {
            Self::Disk {
                free_kb,
                min_gb,
                tmpdir,
            } => format!(
                "disk: {free_kb} KiB free in {tmpdir} (TMPDIR), under SPAWN_GATE_MIN_FREE_GB={min_gb} \
                 ({} KiB)",
                min_gb.saturating_mul(1_048_576)
            ),
            Self::Memory {
                available_mb,
                min_mb,
            } => format!(
                "memory: {available_mb} MiB available (MemAvailable), under \
                 SPAWN_GATE_MIN_FREE_MEMORY_MB={min_mb}"
            ),
            Self::Database {
                server,
                probe,
                error,
            } => format!("database: the test database ({server}) failed \"{probe}\": {error}"),
            Self::Slot { waited_ms, budget } => format!(
                "host scenario slot: waited {} for one of SPAWN_GATE_HOST_JOBS={budget}",
                spoken_ms(*waited_ms)
            ),
        }
    }
}

/// Why [`Room::check`](super::room::Room::check) says the gate may not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RoomFailure {
    /// A check fell short: no room to judge now, not a verdict. `log` lists
    /// every check made, with its measure and threshold.
    Short { short: Shortfall, log: String },
    /// A threshold that does not parse: an abort, as the gate's exit 3 for a
    /// bad SPAWN_GATE_MIN_FREE_GB.
    Bad(String),
}
