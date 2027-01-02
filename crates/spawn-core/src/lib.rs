//! Spawn domain: types, ports, event normalization, Agent Bridge and

#![forbid(unsafe_code)]
#![warn(missing_docs)]

macro_rules! impl_str_enum {
    ($name:ident, all { $($var:ident => $str:literal),+ $(,)? }) => {
        impl $name {
            /// All variants in declaration order.
            pub const ALL: &'static [Self] = &[$(Self::$var,)+];
            /// Canonical string representation.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$var => $str,)+ }
            }
            /// Parse from the canonical string representation.
            #[must_use]
            pub fn parse(raw: &str) -> Option<Self> {
                match raw { $($str => Some(Self::$var),)+ _ => None }
            }
        }
    };
    ($name:ident, parse { $($var:ident => $str:literal),+ $(,)? }) => {
        impl $name {
            /// Canonical string representation.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$var => $str,)+ }
            }
            /// Parse from the canonical string representation.
            #[must_use]
            pub fn parse(raw: &str) -> Option<Self> {
                match raw { $($str => Some(Self::$var),)+ _ => None }
            }
        }
    };
    ($name:ident, as_str { $($var:ident => $str:literal),+ $(,)? }) => {
        impl $name {
            /// Canonical string representation.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$var => $str,)+ }
            }
        }
    };
    ($name:ident, braced_as_str { $($var:ident => $str:literal),+ $(,)? }) => {
        impl $name {
            /// Canonical string representation.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$var {} => $str,)+ }
            }
        }
    };
    ($name:ident, braced_parse { $($var:ident => $str:literal),+ $(,)? }) => {
        impl $name {
            /// Canonical string representation.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$var {} => $str,)+ }
            }
            /// Parse from the canonical string representation.
            #[must_use]
            pub fn parse(raw: &str) -> Option<Self> {
                match raw { $($str => Some(Self::$var {}),)+ _ => None }
            }
        }
    };
    ($name:ident, braced_parse_ci { $($var:ident => $str:literal),+ $(,)? }) => {
        impl $name {
            /// Canonical string representation.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$var {} => $str,)+ }
            }
            /// Parse from a case-insensitive trimmed string representation.
            #[must_use]
            pub fn parse(raw: &str) -> Option<Self> {
                match raw.trim().to_ascii_lowercase().as_str() {
                    $($str => Some(Self::$var {}),)+
                    _ => None,
                }
            }
        }
    };
}

macro_rules! impl_display_as_str {
    ($($name:ty),+ $(,)?) => {
        $(
            impl ::std::fmt::Display for $name {
                fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                    f.write_str(self.as_str())
                }
            }
        )+
    };
}

macro_rules! impl_default_variant {
    ($($ty:ty => $var:ident),+ $(,)?) => {
        $(
            impl Default for $ty {
                fn default() -> Self {
                    Self::$var {}
                }
            }
        )+
    };
}

pub mod admission;
pub mod agent_events;
pub mod agent_queue;
pub mod authority;
pub mod automation;
#[allow(rustdoc::private_intra_doc_links)]
pub mod bridge;
pub mod command;
#[cfg(feature = "testing")]
pub mod contract;
pub mod control;
pub mod coord;
pub mod cost_reconcile;
pub mod driver;
pub mod driver_codex;
pub mod driver_gemini;
pub mod event;
pub mod evolve;
pub mod feature_coverage;
pub mod feature_deps;
pub mod feature_priority;
/// Cairn-verified zero-unsafe capability priority scoring, band, aging, and gate-priority kernel
/// (`spec/cairn/feature_priority.ca`, `spec/cairn/feature_priority.proof.json`).
#[allow(missing_docs, clippy::manual_range_contains, clippy::manual_clamp)]
#[rustfmt::skip]
pub mod feature_priority_verified;
pub mod follow_up;
pub mod grading;
pub mod id;
pub mod ingest;
pub mod l0_budget;
pub mod mask;
#[cfg(feature = "testing")]
pub mod memory;
pub mod message;
pub mod mission;
pub mod model_policy;
pub mod node_proto;
pub mod observation;
pub mod observe;
pub mod path_role;
pub mod port;
pub mod quota_view;
pub mod redact;
pub mod screen;
pub mod server_error;
pub mod shell;
pub mod stage_progress;
pub mod task_recovery;
/// Cairn-verified zero-unsafe task recovery cooldown/AIMD/reauth/retry-gate kernel
/// (`spec/cairn/task_recovery_aimd.ca`, `spec/cairn/task_recovery_aimd.proof.json`).
#[allow(missing_docs, clippy::manual_range_contains)]
#[rustfmt::skip]
pub mod task_recovery_verified;
pub mod time;
pub mod transcripts;
pub mod tui;
pub mod verified;

/// Cairn-verified node upgrade monotonicity decision (see [`verified::decide_upgrade`]).
pub use verified::{UpgradeDecision, decide_upgrade};

/// Forward selected [`port::TerminalHost`] methods to a struct field.
#[macro_export]
macro_rules! delegate_terminal_host {
    ($f:ident; $($m:ident),+ $(,)?) => {
        $($crate::delegate_terminal_host!(@one $f, $m);)+
    };
    (@one $f:ident, start) => {
        fn start(&self, l: &$crate::port::Launch) -> Result<(), $crate::port::TerminalError> {
            self.$f.start(l)
        }
    };
    (@one $f:ident, stage_text) => {
        fn stage_text(
            &self,
            t: &$crate::id::TerminalName,
            w: &$crate::id::WorkspaceId,
            s: &str,
        ) -> Result<(), $crate::port::TerminalError> {
            self.$f.stage_text(t, w, s)
        }
    };
    (@one $f:ident, submit_staged) => {
        fn submit_staged(
            &self,
            t: &$crate::id::TerminalName,
            w: &$crate::id::WorkspaceId,
        ) -> Result<(), $crate::port::TerminalError> {
            self.$f.submit_staged(t, w)
        }
    };
    (@one $f:ident, send_keys) => {
        fn send_keys(
            &self,
            t: &$crate::id::TerminalName,
            w: &$crate::id::WorkspaceId,
            k: &[&str],
        ) -> Result<(), $crate::port::TerminalError> {
            self.$f.send_keys(t, w, k)
        }
    };
    (@one $f:ident, is_alive) => {
        fn is_alive(
            &self,
            t: &$crate::id::TerminalName,
            w: &$crate::id::WorkspaceId,
        ) -> Result<bool, $crate::port::TerminalError> {
            self.$f.is_alive(t, w)
        }
    };
    (@one $f:ident, capture_tail) => {
        fn capture_tail(
            &self,
            t: &$crate::id::TerminalName,
            w: &$crate::id::WorkspaceId,
            n: usize,
        ) -> Result<String, $crate::port::TerminalError> {
            self.$f.capture_tail(t, w, n)
        }
    };
    (@one $f:ident, capture_snapshot) => {
        fn capture_snapshot(
            &self,
            t: &$crate::id::TerminalName,
            w: &$crate::id::WorkspaceId,
        ) -> Result<Option<$crate::tui::TuiSnapshot>, $crate::port::TerminalError> {
            self.$f.capture_snapshot(t, w)
        }
    };
    (@one $f:ident, read_from) => {
        fn read_from(
            &self,
            w: &$crate::id::WorkspaceId,
            p: &str,
            o: u64,
        ) -> Result<Option<Vec<u8>>, $crate::port::TerminalError> {
            self.$f.read_from(w, p, o)
        }
    };
    (@one $f:ident, write_new) => {
        fn write_new(
            &self,
            w: &$crate::id::WorkspaceId,
            p: &str,
            b: &[u8],
        ) -> Result<bool, $crate::port::TerminalError> {
            self.$f.write_new(w, p, b)
        }
    };
    (@one $f:ident, terminate) => {
        fn terminate(
            &self,
            t: &$crate::id::TerminalName,
            w: &$crate::id::WorkspaceId,
        ) -> Result<(), $crate::port::TerminalError> {
            self.$f.terminate(t, w)
        }
    };
}
