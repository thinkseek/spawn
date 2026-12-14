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
pub mod feature_coverage;
pub mod feature_deps;
pub mod follow_up;
pub mod grading;
pub mod id;
pub mod ingest;
pub mod mask;
#[cfg(feature = "testing")]
pub mod memory;
pub mod message;
pub mod mission;
pub mod node_proto;
pub mod observation;
pub mod observe;
pub mod path_role;
pub mod port;
pub mod redact;
pub mod screen;
pub mod server_error;
pub mod shell;
pub mod task_recovery;
pub mod time;
pub mod transcripts;
pub mod tui;
