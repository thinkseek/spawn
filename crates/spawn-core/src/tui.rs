//! Pure Agent Runtime TUI & zero-invasion Herdr control domain types.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::command::NamedKey;
use crate::port::{AgentReading, AgentStatus};
use crate::screen::{AnsiEvent, scan_ansi, strip_ansi};

/// Label key written by Spawn's managed `HerdrCoreHost` on owned terminals
pub const SPAWN_OWNER_LABEL: &str = "spawn_owner";

/// Label key holding the logical `TerminalName` on Spawn-owned terminals
pub const SPAWN_TERMINAL_LABEL: &str = "spawn_terminal";

/// Label key holding the `WorkspaceId` string on Spawn-owned terminals
pub const SPAWN_WORKSPACE_LABEL: &str = "spawn_workspace";

/// Label key holding the remote `spawn_remote_jobs.job_id` set by `spawn-node`
pub const SPAWN_JOB_ID_LABEL: &str = "spawn_job_id";

/// Modifier bits carried by a [`KeyChord`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct KeyModifiers(u8);

impl KeyModifiers {
    const CTRL: u8 = 1 << 0;
    const ALT: u8 = 1 << 1;
    const SHIFT: u8 = 1 << 2;

    /// Empty modifier set.
    pub const fn none() -> Self {
        Self(0)
    }

    /// Whether Ctrl is active.
    pub const fn ctrl(self) -> bool {
        self.0 & Self::CTRL != 0
    }

    /// Whether Alt/Meta/Option is active.
    pub const fn alt(self) -> bool {
        self.0 & Self::ALT != 0
    }

    /// Whether Shift is active.
    pub const fn shift(self) -> bool {
        self.0 & Self::SHIFT != 0
    }

    /// Whether no modifiers are active.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    fn set_bit(&mut self, bit: u8, name: &str, raw: &str) -> Result<(), String> {
        if self.0 & bit != 0 {
            return Err(format!("duplicate {name} modifier in {raw:?}"));
        }
        self.0 |= bit;
        Ok(())
    }
}

/// Closed set of VT function keys supported by `herdr-core::keys::encode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FunctionKey {
    /// `f1`
    F1,
    /// `f2`
    F2,
    /// `f3`
    F3,
    /// `f4`
    F4,
    /// `f5`
    F5,
    /// `f6`
    F6,
    /// `f7`
    F7,
    /// `f8`
    F8,
    /// `f9`
    F9,
    /// `f10`
    F10,
    /// `f11`
    F11,
    /// `f12`
    F12,
}

impl FunctionKey {
    const NAMES: [&'static str; 12] = [
        "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8", "f9", "f10", "f11", "f12",
    ];
    const ALL: [Self; 12] = [
        Self::F1,
        Self::F2,
        Self::F3,
        Self::F4,
        Self::F5,
        Self::F6,
        Self::F7,
        Self::F8,
        Self::F9,
        Self::F10,
        Self::F11,
        Self::F12,
    ];

    /// Canonical lowercase key specification string (`"f1"`..=`"f12"`).
    pub const fn as_str(self) -> &'static str {
        Self::NAMES[self as usize]
    }

    fn from_lower_token(lower: &str) -> Option<Self> {
        Self::NAMES
            .iter()
            .position(|&s| s == lower)
            .map(|i| Self::ALL[i])
    }
}

/// Validated printable ASCII key character supported by `herdr-core::keys::encode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyChar(char);

impl KeyChar {
    /// Validates and wraps a printable ASCII key (`a..=z`, `0..=9`, or
    pub fn new(ch: char) -> Result<Self, String> {
        if is_supported_key_char(ch) {
            Ok(Self(ch))
        } else {
            Err(format!("unsupported VT key char {ch:?}"))
        }
    }

    /// Underlying validated ASCII character.
    pub const fn as_char(self) -> char {
        self.0
    }
}

/// Primary key within a [`KeyChord`], aligned with `herdr-core::keys::encode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyCode {
    /// Escape key (`esc`).
    Escape,
    /// Enter / Return key (`enter`).
    Enter,
    /// Tab key (`tab`).
    Tab,
    /// Backspace key (`backspace`).
    Backspace,
    /// Space bar (`space`).
    Space,
    /// Delete key (`delete`).
    Delete,
    /// Insert key (`insert`).
    Insert,
    /// Home key (`home`).
    Home,
    /// End key (`end`).
    End,
    /// PageUp key (`pageup`).
    PageUp,
    /// PageDown key (`pagedown`).
    PageDown,
    /// Up arrow (`up`).
    Up,
    /// Down arrow (`down`).
    Down,
    /// Left arrow (`left`).
    Left,
    /// Right arrow (`right`).
    Right,
    /// Function key (`f1` through `f12`).
    Function(FunctionKey),
    /// Validated printable ASCII key supported by Herdr's VT encoder.
    Char(KeyChar),
}

const SPECIAL_KEYS: [(KeyCode, &str, &str, &str); 15] = [
    (KeyCode::Escape, "esc", "escape", "Escape"),
    (KeyCode::Enter, "enter", "return", "Enter"),
    (KeyCode::Tab, "tab", "", "Tab"),
    (KeyCode::Backspace, "backspace", "bspace", "BSpace"),
    (KeyCode::Space, "space", "", "Space"),
    (KeyCode::Delete, "delete", "del", "DC"),
    (KeyCode::Insert, "insert", "", "IC"),
    (KeyCode::Home, "home", "", "Home"),
    (KeyCode::End, "end", "", "End"),
    (KeyCode::PageUp, "pageup", "pgup", "PPage"),
    (KeyCode::PageDown, "pagedown", "pgdn", "NPage"),
    (KeyCode::Up, "up", "", "Up"),
    (KeyCode::Down, "down", "", "Down"),
    (KeyCode::Left, "left", "", "Left"),
    (KeyCode::Right, "right", "", "Right"),
];

const NAMED_KEY_PAIRS: [(NamedKey, KeyCode); 17] = [
    (NamedKey::Escape, KeyCode::Escape),
    (NamedKey::Up, KeyCode::Up),
    (NamedKey::Down, KeyCode::Down),
    (NamedKey::Left, KeyCode::Left),
    (NamedKey::Right, KeyCode::Right),
    (NamedKey::Enter, KeyCode::Enter),
    (NamedKey::Y, KeyCode::Char(KeyChar('y'))),
    (NamedKey::N, KeyCode::Char(KeyChar('n'))),
    (NamedKey::Digit1, KeyCode::Char(KeyChar('1'))),
    (NamedKey::Digit2, KeyCode::Char(KeyChar('2'))),
    (NamedKey::Digit3, KeyCode::Char(KeyChar('3'))),
    (NamedKey::Digit4, KeyCode::Char(KeyChar('4'))),
    (NamedKey::Digit5, KeyCode::Char(KeyChar('5'))),
    (NamedKey::Digit6, KeyCode::Char(KeyChar('6'))),
    (NamedKey::Digit7, KeyCode::Char(KeyChar('7'))),
    (NamedKey::Digit8, KeyCode::Char(KeyChar('8'))),
    (NamedKey::Digit9, KeyCode::Char(KeyChar('9'))),
];

impl KeyCode {
    fn from_token(token: &str) -> Result<Self, String> {
        let lower = token.to_ascii_lowercase();
        let mut chars = lower.chars();
        if let (Some(ch), None) = (chars.next(), chars.next())
            && let Ok(key_char) = KeyChar::new(ch)
        {
            return Ok(Self::Char(key_char));
        }
        if let Some(fkey) = FunctionKey::from_lower_token(&lower) {
            return Ok(Self::Function(fkey));
        }
        if let Some(&(code, _, _, _)) = SPECIAL_KEYS.iter().find(|&&(_, herdr, alias, _)| {
            lower == herdr || (!alias.is_empty() && lower == alias && alias != "bspace")
        }) {
            return Ok(code);
        }
        if lower == "backslash" {
            return Ok(Self::Char(KeyChar('\\')));
        }
        if lower.starts_with("digit") && lower.len() == 6 {
            let ch = lower.as_bytes()[5] as char;
            return if ch.is_ascii_digit() {
                Ok(Self::Char(KeyChar(ch)))
            } else {
                Err(format!("unsupported digit key {token:?}"))
            };
        }
        Err(format!("unsupported VT key {token:?}"))
    }

    fn push_herdr_name(self, out: &mut String) {
        if let Some(&(_, herdr, _, _)) = SPECIAL_KEYS.iter().find(|&&(k, _, _, _)| k == self) {
            out.push_str(herdr);
        } else if let Self::Function(fkey) = self {
            out.push_str(fkey.as_str());
        } else if let Self::Char(ch) = self {
            out.push(ch.as_char());
        }
    }
}

fn is_supported_key_char(ch: char) -> bool {
    ch.is_ascii_lowercase()
        || ch.is_ascii_digit()
        || matches!(
            ch,
            '`' | '\\' | '[' | ']' | ',' | '=' | '-' | '.' | '\'' | ';' | '/'
        )
}

/// Canonical VT key chord sent to `herdr-core` `terminal.keys`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyChord {
    /// Active key modifiers.
    pub modifiers: KeyModifiers,
    /// Primary key code.
    pub code: KeyCode,
}

impl KeyChord {
    /// Builds a [`KeyChord`] without modifiers.
    pub const fn plain(code: KeyCode) -> Self {
        Self {
            modifiers: KeyModifiers::none(),
            code,
        }
    }

    /// Fail-closed parser for VT key specs (`"ctrl+c"`, `"shift+tab"`, `"f5"`, `"down"`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() || raw.chars().any(char::is_whitespace) {
            return Err(format!(
                "invalid key chord {raw:?}: empty or contains whitespace"
            ));
        }
        let parts: Vec<&str> = raw.split('+').collect();
        if parts.iter().any(|part| part.is_empty()) {
            return Err(format!("invalid key chord {raw:?}: empty '+' segment"));
        }
        let (&key_token, modifier_tokens) = parts
            .split_last()
            .ok_or_else(|| format!("invalid key chord {raw:?}"))?;
        let mut modifiers = KeyModifiers::none();
        for token in modifier_tokens {
            match token.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => modifiers.set_bit(KeyModifiers::CTRL, "ctrl", raw)?,
                "alt" | "meta" | "opt" => modifiers.set_bit(KeyModifiers::ALT, "alt", raw)?,
                "shift" => modifiers.set_bit(KeyModifiers::SHIFT, "shift", raw)?,
                other => return Err(format!("unknown modifier {other:?} in {raw:?}")),
            }
        }
        let code = KeyCode::from_token(key_token)?;
        Ok(Self { modifiers, code })
    }

    /// Canonical specification string accepted by `herdr-core::keys::encode`.
    pub fn to_herdr_spec(&self) -> String {
        let mut out = String::new();
        if self.modifiers.ctrl() {
            out.push_str("ctrl+");
        }
        if self.modifiers.alt() {
            out.push_str("alt+");
        }
        if self.modifiers.shift() {
            out.push_str("shift+");
        }
        self.code.push_herdr_name(&mut out);
        out
    }

    /// Parses a legacy tmux-style key name (`"Enter"`, `"BTab"`, `"C-c"`, `"M-x"`,
    pub fn from_legacy_key_name(raw: &str) -> Result<Self, String> {
        if raw.is_empty() || raw.chars().any(char::is_whitespace) {
            return Err(format!(
                "invalid key chord {raw:?}: empty or contains whitespace"
            ));
        }
        let mut rest = raw;
        let mut modifiers = KeyModifiers::none();
        while rest.len() > 2 {
            let Some((prefix, tail)) = rest.split_at_checked(2) else {
                break;
            };
            if prefix.eq_ignore_ascii_case("C-") {
                modifiers.set_bit(KeyModifiers::CTRL, "ctrl", raw)?;
            } else if prefix.eq_ignore_ascii_case("M-") {
                modifiers.set_bit(KeyModifiers::ALT, "alt", raw)?;
            } else if prefix.eq_ignore_ascii_case("S-") {
                modifiers.set_bit(KeyModifiers::SHIFT, "shift", raw)?;
            } else {
                break;
            }
            rest = tail;
        }
        let alias = match rest.to_ascii_lowercase().as_str() {
            "btab" => {
                modifiers.set_bit(KeyModifiers::SHIFT, "shift", raw)?;
                Some(KeyCode::Tab)
            }
            "bspace" => Some(KeyCode::Backspace),
            "dc" => Some(KeyCode::Delete),
            "ic" => Some(KeyCode::Insert),
            "ppage" => Some(KeyCode::PageUp),
            "npage" => Some(KeyCode::PageDown),
            _ => None,
        };
        if let Some(code) = alias {
            return Ok(Self { modifiers, code });
        }
        let parsed = Self::parse(rest)?;
        if modifiers.0 & parsed.modifiers.0 != 0 {
            return Err(format!("duplicate modifier in {raw:?}"));
        }
        Ok(Self {
            modifiers: KeyModifiers(modifiers.0 | parsed.modifiers.0),
            code: parsed.code,
        })
    }

    /// Maps an unmodified chord to its closed [`NamedKey`] audit-command variant,
    pub const fn to_named_key(&self) -> Option<NamedKey> {
        if !self.modifiers.is_empty() {
            return None;
        }
        let mut i = 0;
        while i < NAMED_KEY_PAIRS.len() {
            let (named, code) = NAMED_KEY_PAIRS[i];
            let matched = match (self.code, code) {
                (KeyCode::Escape, KeyCode::Escape)
                | (KeyCode::Up, KeyCode::Up)
                | (KeyCode::Down, KeyCode::Down)
                | (KeyCode::Left, KeyCode::Left)
                | (KeyCode::Right, KeyCode::Right)
                | (KeyCode::Enter, KeyCode::Enter) => true,
                (KeyCode::Char(a), KeyCode::Char(b)) => a.as_char() == b.as_char(),
                _ => false,
            };
            if matched {
                return Some(named);
            }
            i += 1;
        }
        None
    }

    /// Converts this chord into a legacy tmux key name for fallback adapters.
    pub fn to_legacy_tmux_name(&self) -> String {
        if self.modifiers.0 == KeyModifiers::SHIFT && self.code == KeyCode::Tab {
            return "BTab".to_string();
        }
        let mut out = String::new();
        for (active, prefix) in [
            (self.modifiers.ctrl(), "C-"),
            (self.modifiers.alt(), "M-"),
            (self.modifiers.shift(), "S-"),
        ] {
            if active {
                out.push_str(prefix);
            }
        }
        if let Some(&(_, _, _, tmux)) = SPECIAL_KEYS.iter().find(|&&(k, _, _, _)| k == self.code) {
            out.push_str(tmux);
        } else if let KeyCode::Function(fkey) = self.code {
            out.push('F');
            out.push_str(&fkey.as_str()[1..]);
        } else if let KeyCode::Char(ch) = self.code {
            out.push(ch.as_char());
        }
        out
    }
}

impl From<NamedKey> for KeyChord {
    fn from(key: NamedKey) -> Self {
        let code = NAMED_KEY_PAIRS
            .iter()
            .find(|&&(k, _)| k == key)
            .map_or(KeyCode::Escape, |&(_, c)| c);
        Self::plain(code)
    }
}

impl fmt::Display for KeyChord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_herdr_spec())
    }
}

impl Serialize for KeyChord {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_herdr_spec())
    }
}

impl<'de> Deserialize<'de> for KeyChord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let spec = String::deserialize(deserializer)?;
        Self::parse(&spec).map_err(DeError::custom)
    }
}

/// Validated non-empty sequence of [`KeyChord`]s sent in a single `terminal.keys` RPC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyChordSequence(Vec<KeyChord>);

impl KeyChordSequence {
    /// Wraps `keys`, failing if `keys` is empty.
    pub fn new(keys: Vec<KeyChord>) -> Result<Self, String> {
        if keys.is_empty() {
            return Err("key chord sequence must contain at least one key".to_string());
        }
        Ok(Self(keys))
    }

    /// Constructs a one-key sequence.
    pub fn single(key: KeyChord) -> Self {
        Self(vec![key])
    }

    /// Parses a non-empty legacy key slice (`&["y", "Enter"]`, `&["BTab"]`) into a
    pub fn from_legacy_keys(keys: &[&str]) -> Result<Self, String> {
        let parsed = keys
            .iter()
            .map(|raw| KeyChord::from_legacy_key_name(raw))
            .collect::<Result<Vec<_>, _>>()?;
        Self::new(parsed)
    }

    /// Ordered slice of validated key chords.
    pub fn as_slice(&self) -> &[KeyChord] {
        &self.0
    }
}

impl Serialize for KeyChordSequence {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for KeyChordSequence {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let keys = Vec::<KeyChord>::deserialize(deserializer)?;
        Self::new(keys).map_err(DeError::custom)
    }
}

/// Maximum UTF-8 byte length of a [`TerminalAddress`], matching the database
pub const MAX_TERMINAL_ADDRESS_BYTES: usize = 256;

/// Validated terminal address (`"<terminal>"` or `"<machine>/<terminal>"`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct TerminalAddress(String);

fn has_valid_terminal_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || matches!(ch, '?' | '#' | '%' | '\\'))
}

impl TerminalAddress {
    /// Parses and validates a terminal address fail-closed.
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty()
            || raw.len() > MAX_TERMINAL_ADDRESS_BYTES
            || raw.starts_with('/')
            || raw.ends_with('/')
            || raw.contains("//")
        {
            return Err(format!("invalid terminal address {raw:?}"));
        }
        let mut segments = raw.split('/');
        let first = segments
            .next()
            .filter(|seg| has_valid_terminal_segment(seg))
            .ok_or_else(|| format!("invalid terminal address {raw:?}"))?;
        if let Some(second) = segments.next() {
            if !has_valid_terminal_segment(second) || segments.next().is_some() {
                return Err(format!("invalid terminal address {raw:?}"));
            }
            let _ = first;
        }
        Ok(Self(raw.to_string()))
    }

    /// Full validated address string (`"t1"` or `"n252/t1"`).
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns `true` when this address includes a federated machine prefix (`n252/t1`).
    pub fn is_federated(&self) -> bool {
        self.0.contains('/')
    }

    /// Optional federated peer machine prefix (`"n252"` in `"n252/t1"`).
    pub fn machine(&self) -> Option<&str> {
        self.0.split_once('/').map(|(machine, _)| machine)
    }

    /// Local terminal identifier (`"t1"` in both `"t1"` and `"n252/t1"`).
    pub fn terminal(&self) -> &str {
        self.0
            .split_once('/')
            .map_or(self.0.as_str(), |(_, term)| term)
    }
}

impl fmt::Display for TerminalAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for TerminalAddress {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for TerminalAddress {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(DeError::custom)
    }
}

/// Provenance of a discovered Herdr terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TerminalOrigin {
    /// Terminal created and labelled by Spawn (`spawn_owner` + `spawn_terminal`).
    SpawnManaged {
        /// Owning Spawn loop session label.
        owner_session: String,
        /// Spawn terminal name label (`spawn-...`).
        terminal_name: String,
        /// Optional workspace label carried by the terminal.
        workspace: Option<String>,
    },
    /// Terminal launched externally outside Spawn's own label ownership.
    External {},
}

impl TerminalOrigin {
    /// Derives [`TerminalOrigin`] from a terminal's label map.
    pub fn from_labels(labels: &BTreeMap<String, String>) -> Self {
        match (
            labels.get(SPAWN_OWNER_LABEL),
            labels.get(SPAWN_TERMINAL_LABEL),
        ) {
            (Some(owner_session), Some(terminal_name)) => Self::SpawnManaged {
                owner_session: owner_session.clone(),
                terminal_name: terminal_name.clone(),
                workspace: labels.get(SPAWN_WORKSPACE_LABEL).cloned(),
            },
            (None, Some(terminal_name))
                if labels
                    .get(SPAWN_JOB_ID_LABEL)
                    .is_some_and(|job| !job.trim().is_empty()) =>
            {
                Self::SpawnManaged {
                    owner_session: "spawn".to_string(),
                    terminal_name: terminal_name.clone(),
                    workspace: labels.get(SPAWN_WORKSPACE_LABEL).cloned(),
                }
            }
            _ => Self::External {},
        }
    }
}

/// Mutually exclusive reason a terminal process stopped running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExitCause {
    /// Process exited normally with a numeric status code.
    Code {
        /// Exit status code reported by the OS.
        code: i32,
    },
    /// Process terminated due to a signal.
    Signal {
        /// Signal number reported by the OS/host.
        signal: i32,
    },
    /// Process ended without a numeric exit code or signal (e.g. `holder_lost` or `killed`).
    Lost {
        /// Optional Herdr termination reason string.
        reason: Option<String>,
    },
}

impl ExitCause {
    /// Parses Herdr's mutually exclusive `exit_code` / `signal` / `reason` fields fail-closed.
    pub fn from_herdr(
        code: Option<i32>,
        signal: Option<i32>,
        reason: Option<String>,
    ) -> Result<Self, String> {
        match (code, signal) {
            (Some(exit_code), Some(sig)) => Err(format!(
                "contradictory Herdr exit state: both exit_code={exit_code} and signal={sig} are set"
            )),
            (Some(exit_code), None) => Ok(Self::Code { code: exit_code }),
            (None, Some(sig)) => Ok(Self::Signal { signal: sig }),
            (None, None) => Ok(Self::Lost { reason }),
        }
    }
}

/// Live vs exited execution state reported by Herdr for a terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum TerminalLiveState {
    /// Terminal is currently running.
    Live {
        /// Foreground process PID when known.
        pid: Option<u32>,
    },
    /// Terminal finished or lost its program.
    Exited {
        /// Structured mutually exclusive exit cause.
        cause: ExitCause,
    },
}

/// Closed 7-state agent execution phase carried across the node bridge and UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPhase {
    /// Agent is actively executing a turn or background work.
    Working,
    /// Agent is waiting for free-form or multiple-choice user input.
    WaitingInput,
    /// Agent is waiting for explicit operator approval on a pending request.
    WaitingApproval,
    /// Agent is temporarily paused by provider quota or rate limiting.
    RateLimited,
    /// Agent is idle at its prompt with no active work.
    Idle,
    /// Agent encountered an execution or runtime error.
    Error,
    /// Agent phase cannot be determined.
    Unknown,
}

impl AgentPhase {
    /// Map this fine-grained phase onto the legacy 4-state wire status string.
    #[must_use]
    pub const fn compat_legacy_status(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::WaitingInput | Self::WaitingApproval | Self::RateLimited => "blocked",
            Self::Idle => "idle",
            Self::Error | Self::Unknown => "unknown",
        }
    }
}

/// Maximum number of selections permitted in one multi-select answer value.
pub const MAX_RESPOND_ANSWER_ITEMS: usize = 32;
/// Maximum total Unicode scalar values permitted in one answer value.
pub const MAX_RESPOND_ANSWER_CHARS: usize = 4096;
/// Maximum total UTF-8 byte length permitted in one answer value.
pub const MAX_RESPOND_ANSWER_BYTES: usize = MAX_RESPOND_ANSWER_CHARS * 4;

/// Backwards-compatible typed answer value for `terminal.respond` `user_input` questions.
///
/// - [`RespondAnswerValue::Single`] serializes as a plain JSON string (100% compatible with legacy nodes).
/// - [`RespondAnswerValue::Multi`] serializes as a JSON array of strings for multi-select questions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RespondAnswerValue {
    /// Single string answer (single-select, free text, or legacy joined fallback).
    Single(String),
    /// Typed multi-select list of answers.
    Multi(Vec<String>),
}

impl RespondAnswerValue {
    /// Validate NUL absence, multi-select item cap (`<= 32`), and total length bounds.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Single(s) => {
                !s.as_bytes().contains(&0)
                    && s.len() <= MAX_RESPOND_ANSWER_BYTES
                    && s.chars().count() <= MAX_RESPOND_ANSWER_CHARS
            }
            Self::Multi(xs) => {
                xs.len() <= MAX_RESPOND_ANSWER_ITEMS
                    && !xs.iter().any(|s| s.as_bytes().contains(&0))
                    && xs.iter().map(String::len).sum::<usize>() <= MAX_RESPOND_ANSWER_BYTES
                    && xs.iter().map(|s| s.chars().count()).sum::<usize>()
                        <= MAX_RESPOND_ANSWER_CHARS
            }
        }
    }
}

impl From<String> for RespondAnswerValue {
    fn from(value: String) -> Self {
        Self::Single(value)
    }
}

impl From<Vec<String>> for RespondAnswerValue {
    fn from(value: Vec<String>) -> Self {
        Self::Multi(value)
    }
}

/// Global terminal record discovered directly from `herdr-core` without label filtering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredTerminal {
    /// Node supports structured turn control for this session.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub structured_driver: bool,
    /// Structured backend selected on the node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver_kind: Option<String>,
    /// Terminal address on the core (`"t1"`) or remote core (`"n252/t1"`).
    pub address: String,
    /// Peer machine name when `address` carried a `machine/` prefix.
    pub machine: Option<String>,
    /// Optional human-assigned Herdr terminal name.
    pub name: Option<String>,
    /// Whether this terminal is Spawn-managed or externally launched.
    pub origin: TerminalOrigin,
    /// Current runtime liveness state (with `pid` nested in `Live`).
    pub state: TerminalLiveState,
    /// Working directory of the terminal.
    pub cwd: String,
    /// Window / OSC terminal title.
    pub title: String,
    /// Original argv launched inside the terminal.
    pub argv: Vec<String>,
    /// Arbitrary metadata labels attached to the terminal.
    pub labels: BTreeMap<String, String>,
    /// Terminal width in columns.
    pub cols: u16,
    /// Terminal height in rows.
    pub rows: u16,
    /// Detected agent runtime name (`"claude"`, `"agy"`, `"codex"`, ...), if any.
    pub agent: Option<String>,
    /// Observed coarse agent activity status.
    pub agent_status: AgentStatus,
    /// Optional fine-grained 7-state agent execution phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_phase: Option<AgentPhase>,
    /// Concise human-readable current activity line (<= 120 chars, no NUL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_activity: Option<String>,
    /// Bounded plain-text tail lines from the live terminal screen (<= 8 lines, <= 120 chars each).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_preview: Option<Vec<String>>,
    /// Auto-discovered native session attachment when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<crate::agent_events::SessionAttachment>,
    /// Host-observed process tree, memory, and session discovery telemetry when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry: Option<crate::agent_events::TerminalTelemetrySummary>,
    /// Monotonic turn counter tracked by `herdr-core`.
    pub turn: u64,
    /// Whether `keep` keeps a shell open after the initial program drops.
    pub keep: bool,
}

impl DiscoveredTerminal {
    /// Foreground process PID when [`TerminalLiveState::Live`], otherwise `None`.
    pub const fn pid(&self) -> Option<u32> {
        match self.state {
            TerminalLiveState::Live { pid } => pid,
            TerminalLiveState::Exited { .. } => None,
        }
    }

    /// Redact embedded credentials and sanitize display text in discovered metadata.
    pub fn redact_metadata(&mut self) {
        let clean = |raw: &str| sanitize_metadata_field(raw, MAX_METADATA_FIELD_CHARS);
        let clean_opt = |value: &mut Option<String>, cap: usize| {
            if let Some(text) = value {
                *text = sanitize_metadata_field(text, cap);
            }
        };
        clean_opt(&mut self.driver_kind, MAX_TUI_TITLE_CHARS);
        self.address = sanitize_metadata_field(&self.address, MAX_TUI_TITLE_CHARS);
        clean_opt(&mut self.machine, MAX_TUI_TITLE_CHARS);
        self.name = self.name.as_deref().map(sanitize_title);
        self.cwd = clean(&self.cwd);
        self.title = sanitize_title(&self.title);
        self.argv = self.argv.iter().map(|arg| clean(arg)).collect();
        self.labels = self
            .labels
            .iter()
            .map(|(key, value)| (clean(key), clean(value)))
            .collect();
        self.agent = self
            .agent
            .as_deref()
            .map(sanitize_title)
            .filter(|s| !s.is_empty());
        self.current_activity = self
            .current_activity
            .as_deref()
            .map(|s| sanitize_title(s).chars().take(120).collect())
            .filter(|s: &String| !s.is_empty());
        self.screen_preview = self
            .screen_preview
            .as_deref()
            .and_then(sanitize_screen_preview);
        match &mut self.origin {
            TerminalOrigin::SpawnManaged {
                owner_session,
                terminal_name,
                workspace,
            } => {
                *owner_session = sanitize_metadata_field(owner_session, MAX_TUI_TITLE_CHARS);
                *terminal_name = sanitize_metadata_field(terminal_name, MAX_TUI_TITLE_CHARS);
                clean_opt(workspace, MAX_METADATA_FIELD_CHARS);
            }
            TerminalOrigin::External {} => {}
        }
        if let TerminalLiveState::Exited {
            cause: ExitCause::Lost {
                reason: Some(reason),
            },
        } = &mut self.state
        {
            *reason = clean(reason);
        }
        if let Some(session) = &mut self.session {
            session.path = clean(&session.path);
            clean_opt(&mut session.native_session_id, MAX_TUI_TITLE_CHARS);
            clean_opt(&mut session.cwd, MAX_METADATA_FIELD_CHARS);
        }
        if let Some(telemetry) = &mut self.telemetry {
            clean_opt(&mut telemetry.active_command, MAX_METADATA_FIELD_CHARS);
            if let crate::agent_events::SessionDiscoveryStatus::ReadFailed { reason } =
                &mut telemetry.discovery_status
            {
                *reason = clean(reason);
            }
        }
    }
}

/// Maximum number of lines kept in [`DiscoveredTerminal::screen_preview`].
pub const SCREEN_PREVIEW_MAX_LINES: usize = 8;
/// Maximum character count per line in [`DiscoveredTerminal::screen_preview`].
pub const SCREEN_PREVIEW_MAX_LINE_CHARS: usize = 120;
/// Maximum character count of a sanitized terminal title.
pub const MAX_TUI_TITLE_CHARS: usize = 256;
const MAX_METADATA_FIELD_CHARS: usize = 4096;

fn sanitize_metadata_field(raw: &str, max_chars: usize) -> String {
    crate::redact::redact(&clean_plain_line(raw))
        .chars()
        .take(max_chars)
        .collect()
}

/// Whether `c` is a Unicode bidi override/isolate or invisible display-format control.
fn is_display_format_control(c: char) -> bool {
    matches!(
        c,
        '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

fn clean_preview_line(stripped: &str) -> String {
    let clean: String = stripped
        .chars()
        .filter(|ch| !ch.is_control() && !is_display_format_control(*ch))
        .collect();
    crate::redact::redact(&clean)
        .trim_end()
        .chars()
        .take(SCREEN_PREVIEW_MAX_LINE_CHARS)
        .collect()
}

/// Strips ANSI escapes and control characters, redacts credentials, and bounds a title.
pub fn sanitize_title(raw: &str) -> String {
    crate::redact::redact(&clean_plain_line(raw))
        .chars()
        .take(MAX_TUI_TITLE_CHARS)
        .collect()
}

/// Extracts up to 8 bounded plain-text tail lines (`<= 120` chars, control-free) for Mini-Monitor display.
pub fn extract_screen_preview(raw_text: &str) -> Option<Vec<String>> {
    let clean = strip_ansi(raw_text);
    let mut non_empty: Vec<String> = clean
        .lines()
        .map(clean_preview_line)
        .filter(|line| !line.trim().is_empty())
        .collect();
    if non_empty.is_empty() {
        return None;
    }
    if non_empty.len() > SCREEN_PREVIEW_MAX_LINES {
        let drain_end = non_empty.len() - SCREEN_PREVIEW_MAX_LINES;
        non_empty.drain(..drain_end);
    }
    Some(non_empty)
}

/// Bounds and sanitizes an existing preview slice (`<= 8` lines, `<= 120` chars, control-free).
pub fn sanitize_screen_preview(lines: &[String]) -> Option<Vec<String>> {
    let mut cleaned: Vec<String> = lines
        .iter()
        .map(|line| clean_preview_line(&strip_ansi(line)))
        .filter(|line| !line.trim().is_empty())
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    if cleaned.len() > SCREEN_PREVIEW_MAX_LINES {
        let drain_end = cleaned.len() - SCREEN_PREVIEW_MAX_LINES;
        cleaned.drain(..drain_end);
    }
    Some(cleaned)
}

/// How a snapshot's underlying terminal screen buffer was captured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReadMode {
    /// Visible screen buffer only.
    Screen {},
    /// Main screen combined with scrollback history.
    History {},
    /// Alt-screen full-screen application captured by scrolling/stitching.
    Stitched {},
    /// Unrecognized future `how` value preserved verbatim.
    Other {
        /// Raw `how` value preserved verbatim.
        detail: String,
    },
}

impl ReadMode {
    /// Parses Herdr's `ReadResult.how` string.
    pub fn parse(raw: &str) -> Self {
        match raw {
            "screen" => Self::Screen {},
            "history" => Self::History {},
            "stitched" => Self::Stitched {},
            other => Self::Other {
                detail: other.to_string(),
            },
        }
    }
}

/// Zero-based cursor coordinates reported by styled VT capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CursorPos {
    /// Zero-based screen row.
    pub row: u16,
    /// Zero-based screen column.
    pub col: u16,
}

/// Visual fidelity preserved inside a [`TuiSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "fidelity", rename_all = "snake_case", deny_unknown_fields)]
pub enum SnapshotFidelity {
    /// Captured via framed `terminal.attach(observe: true)` retaining SGR styles,
    StyledVt {
        /// Zero-based terminal cursor coordinates when present in paint output.
        cursor: Option<CursorPos>,
        /// Whether the alternate screen buffer was active at capture time.
        alt_screen: bool,
        /// Canonicalized visible lines preserving SGR sequences.
        styled_lines: Vec<String>,
    },
    /// Captured via `terminal.read`, which strips SGR styles and cursor state.
    PlainTextOnly {
        /// Source mode of the plain-text capture.
        read_mode: ReadMode,
        /// False if full requested scrollback or stitched history was truncated.
        complete: bool,
        /// Optional Herdr reason why alt-screen scrolling stopped (`"working"`, `"blocked"`, `"error"`).
        why: Option<String>,
    },
}

/// Optimistic pre-flight screen digest returned by [`TuiSnapshot::guard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScreenGuard(u64);

impl ScreenGuard {
    /// Wraps a raw FNV-1a snapshot digest.
    pub const fn from_raw(digest: u64) -> Self {
        Self(digest)
    }

    /// Parses a screen guard from `0x`/`0X`-prefixed hex (`1..=16` hex digits),
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() || raw.chars().any(char::is_whitespace) {
            return Err(format!("invalid screen guard {raw:?}"));
        }
        if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
            if hex.is_empty() || hex.len() > 16 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("invalid hex screen guard {raw:?}"));
            }
            return u64::from_str_radix(hex, 16)
                .map(Self)
                .map_err(|err| format!("invalid hex screen guard {raw:?}: {err}"));
        }
        if raw.bytes().all(|b| b.is_ascii_digit()) {
            return raw
                .parse::<u64>()
                .map(Self)
                .map_err(|err| format!("invalid screen guard {raw:?}: {err}"));
        }
        if raw.len() == 16 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
            return u64::from_str_radix(raw, 16)
                .map(Self)
                .map_err(|err| format!("invalid hex screen guard {raw:?}: {err}"));
        }
        Err(format!("invalid screen guard {raw:?}"))
    }

    /// Underlying 64-bit FNV-1a digest.
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for ScreenGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#018x}", self.0)
    }
}

impl Serialize for ScreenGuard {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ScreenGuard {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct GuardVisitor;

        impl serde::de::Visitor<'_> for GuardVisitor {
            type Value = ScreenGuard;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a canonical hex/decimal ScreenGuard string or u64")
            }

            fn visit_u64<E: DeError>(self, value: u64) -> Result<Self::Value, E> {
                Ok(ScreenGuard::from_raw(value))
            }

            fn visit_str<E: DeError>(self, value: &str) -> Result<Self::Value, E> {
                ScreenGuard::parse(value).map_err(DeError::custom)
            }
        }

        deserializer.deserialize_any(GuardVisitor)
    }
}

/// A selectable choice detected on an interactive TUI screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiChoice {
    /// Explicit numeric shortcut (`1..=9`), when displayed.
    pub index: Option<u8>,
    /// Choice label text (ANSI sequences stripped and trimmed).
    pub label: String,
    /// Whether cursor marker (`❯`, `▸`, `▶`, `>`, `●`, `[*]`) or SGR reverse-video highlights it.
    pub selected: bool,
    /// Zero-based line index inside [`TuiSnapshot::plain_lines`].
    pub line_index: usize,
}

/// Observer metadata attached to a [`TuiSnapshot`] at construction time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotObservation {
    /// Detected agent runtime name if any.
    pub agent: Option<String>,
    /// Observed coarse agent activity status.
    pub agent_status: AgentStatus,
    /// Matching witness rule name if any.
    pub rule: Option<String>,
    /// Whether a visible blocker/dialog was detected on screen.
    pub blocker_visible: bool,
}

impl Default for SnapshotObservation {
    fn default() -> Self {
        Self {
            agent: None,
            agent_status: AgentStatus::Unknown,
            rule: None,
            blocker_visible: false,
        }
    }
}

/// Raw `terminal.read` plain-text parameters passed to [`TuiSnapshot::from_plain_text`].
#[derive(Debug, Clone)]
pub struct RawPlainSnapshot<'a> {
    /// Target terminal address (`"t1"` or `"machine/t1"`).
    pub address: &'a str,
    /// Terminal width in columns.
    pub cols: u16,
    /// Terminal height in rows.
    pub rows: u16,
    /// Current runtime liveness state reported by `terminal.get`.
    pub live_state: TerminalLiveState,
    /// Source mode reported by `terminal.read`.
    pub how: &'a str,
    /// False if full requested scrollback or stitched history was truncated.
    pub complete: bool,
    /// Optional Herdr reason why alt-screen scrolling stopped.
    pub why: Option<&'a str>,
    /// Optional window title.
    pub title: Option<&'a str>,
    /// Text returned by `terminal.read`.
    pub raw_text: &'a str,
    /// Detected agent runtime name if any.
    pub agent: Option<&'a str>,
    /// Observed coarse agent activity status.
    pub agent_status: AgentStatus,
    /// Matching witness rule name if any.
    pub rule: Option<&'a str>,
    /// Whether a visible blocker/dialog was detected on screen.
    pub blocker_visible: bool,
}

/// Raw framed VT paint parameters passed to [`TuiSnapshot::from_styled_vt`] and
#[derive(Debug, Clone)]
pub struct RawStyledSnapshot<'a> {
    /// Target terminal address (`"t1"` or `"machine/t1"`).
    pub address: &'a str,
    /// Terminal width in columns.
    pub cols: u16,
    /// Terminal height in rows.
    pub rows: u16,
    /// Current runtime liveness state reported by `terminal.get`.
    pub live_state: TerminalLiveState,
    /// Optional window title.
    pub title: Option<&'a str>,
    /// Framed `first_paint` VT stream up to/including DEC mode 9001 marker.
    pub raw_vt: &'a str,
}

/// Integrity-checked structured snapshot of an interactive terminal screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiSnapshot {
    address: String,
    cols: u16,
    rows: u16,
    live_state: TerminalLiveState,
    title: Option<String>,
    fidelity: SnapshotFidelity,
    plain_lines: Vec<String>,
    agent: Option<String>,
    agent_status: AgentStatus,
    agent_phase: Option<AgentPhase>,
    rule: Option<String>,
    blocker_visible: bool,
    choices: Vec<TuiChoice>,
    t3_json: Option<String>,
    snapshot_hash: u64,
}

impl TuiSnapshot {
    fn build(
        meta: (&str, u16, u16, TerminalLiveState, Option<&str>),
        fidelity: SnapshotFidelity,
        plain_lines: Vec<String>,
        choices: Vec<TuiChoice>,
        obs: SnapshotObservation,
    ) -> Self {
        let (address, cols, rows, live_state, title) = meta;
        let mut snap = Self {
            address: address.to_string(),
            cols,
            rows,
            live_state,
            title: title.map(sanitize_title).filter(|s| !s.trim().is_empty()),
            fidelity,
            plain_lines,
            agent: obs
                .agent
                .map(|s| sanitize_title(&s))
                .filter(|s| !s.is_empty()),
            agent_status: obs.agent_status,
            agent_phase: None,
            rule: obs
                .rule
                .map(|s| sanitize_title(&s))
                .filter(|s| !s.is_empty()),
            blocker_visible: obs.blocker_visible,
            choices,
            t3_json: None,
            snapshot_hash: 0,
        };
        snap.snapshot_hash = hash_snapshot_parts(&snap);
        snap
    }

    /// Attaches optional structured T3 Code projection JSON to this snapshot.
    #[must_use]
    pub fn with_t3_json(mut self, t3_json: Option<String>) -> Self {
        self.t3_json = t3_json.filter(|s| !s.is_empty());
        self.snapshot_hash = hash_snapshot_parts(&self);
        self
    }

    /// Optional structured T3 Code projection JSON carried alongside plain lines.
    pub fn t3_json(&self) -> Option<&str> {
        self.t3_json.as_deref()
    }

    /// Attaches optional fine-grained agent execution phase to this snapshot.
    #[must_use]
    pub fn with_agent_phase(mut self, agent_phase: Option<AgentPhase>) -> Self {
        self.agent_phase = agent_phase;
        self.snapshot_hash = hash_snapshot_parts(&self);
        self
    }

    /// Optional fine-grained agent execution phase reported alongside status.
    pub const fn agent_phase(&self) -> Option<AgentPhase> {
        self.agent_phase
    }

    /// Builds a [`TuiSnapshot`] from framed `terminal.attach(observe: true)` VT output
    pub fn from_styled_vt(input: RawStyledSnapshot<'_>, observation: SnapshotObservation) -> Self {
        Self::from_styled_vt_observed(input, |_| observation)
    }

    /// Builds a [`TuiSnapshot`] from framed VT output while computing witness
    pub fn from_styled_vt_observed(
        input: RawStyledSnapshot<'_>,
        observe: impl FnOnce(&[String]) -> SnapshotObservation,
    ) -> Self {
        let (styled_lines, cursor, alt_screen) = parse_herdr_first_paint(input.raw_vt);
        let plain_lines: Vec<String> = styled_lines
            .iter()
            .map(|line| clean_plain_line(line))
            .collect();
        let choices = parse_tui_choices_from_lines(&styled_lines);
        let obs = observe(&plain_lines);
        Self::build(
            (
                input.address,
                input.cols,
                input.rows,
                input.live_state,
                input.title,
            ),
            SnapshotFidelity::StyledVt {
                cursor,
                alt_screen,
                styled_lines,
            },
            plain_lines,
            choices,
            obs,
        )
    }

    /// Builds a plain-text-only [`TuiSnapshot`] from `terminal.read`.
    pub fn from_plain_text(input: RawPlainSnapshot<'_>) -> Self {
        let plain_lines: Vec<String> = input.raw_text.lines().map(clean_plain_line).collect();
        let choices = parse_tui_choices_from_lines(&plain_lines);
        Self::build(
            (
                input.address,
                input.cols,
                input.rows,
                input.live_state,
                input.title,
            ),
            SnapshotFidelity::PlainTextOnly {
                read_mode: ReadMode::parse(input.how),
                complete: input.complete,
                why: input.why.map(str::to_string),
            },
            plain_lines,
            choices,
            SnapshotObservation {
                agent: input.agent.map(str::to_string),
                agent_status: input.agent_status,
                rule: input.rule.map(str::to_string),
                blocker_visible: input.blocker_visible,
            },
        )
    }

    /// Target terminal address (`"t1"` or `"machine/t1"`).
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Terminal width in columns.
    pub const fn cols(&self) -> u16 {
        self.cols
    }

    /// Terminal height in rows.
    pub const fn rows(&self) -> u16 {
        self.rows
    }

    /// Current runtime liveness state captured alongside the screen.
    pub const fn live_state(&self) -> &TerminalLiveState {
        &self.live_state
    }

    /// Current terminal title if non-empty.
    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Visual fidelity preserved by this snapshot (owning any styled VT or plain-text metadata).
    pub const fn fidelity(&self) -> &SnapshotFidelity {
        &self.fidelity
    }

    /// Canonicalized visible lines preserving SGR sequences (`Some` iff [`SnapshotFidelity::StyledVt`]).
    pub fn styled_lines(&self) -> Option<&[String]> {
        match &self.fidelity {
            SnapshotFidelity::StyledVt { styled_lines, .. } => Some(styled_lines.as_slice()),
            SnapshotFidelity::PlainTextOnly { .. } => None,
        }
    }

    /// Source mode of the capture (`Screen` for framed `StyledVt`).
    pub fn read_mode(&self) -> ReadMode {
        match &self.fidelity {
            SnapshotFidelity::StyledVt { .. } => ReadMode::Screen {},
            SnapshotFidelity::PlainTextOnly { read_mode, .. } => read_mode.clone(),
        }
    }

    /// True if capture was complete without truncation.
    pub const fn complete(&self) -> bool {
        match &self.fidelity {
            SnapshotFidelity::StyledVt { .. } => true,
            SnapshotFidelity::PlainTextOnly { complete, .. } => *complete,
        }
    }

    /// Optional Herdr reason why alt-screen scrolling stopped (`"working"`, `"blocked"`, `"error"`).
    pub fn why(&self) -> Option<&str> {
        match &self.fidelity {
            SnapshotFidelity::StyledVt { .. } => None,
            SnapshotFidelity::PlainTextOnly { why, .. } => why.as_deref(),
        }
    }

    /// Visible screen lines with ANSI control sequences stripped.
    pub fn plain_lines(&self) -> &[String] {
        &self.plain_lines
    }

    /// Visible screen lines joined with `'\n'`.
    pub fn plain_text(&self) -> String {
        self.plain_lines.join("\n")
    }

    /// Plain-text lines (trimmed) that carried reverse-video SGR styling in
    pub fn highlighted_lines(&self) -> Vec<String> {
        let SnapshotFidelity::StyledVt { styled_lines, .. } = &self.fidelity else {
            return Vec::new();
        };
        let mut inverse = false;
        styled_lines
            .iter()
            .filter_map(|raw_line| {
                if !line_has_reverse_video_text(raw_line, &mut inverse) {
                    return None;
                }
                let clean = clean_plain_line(raw_line).trim().to_string();
                (!clean.is_empty()).then_some(clean)
            })
            .collect()
    }

    /// First selected choice reported by this snapshot, if any.
    pub fn selected_choice(&self) -> Option<&TuiChoice> {
        self.choices.iter().find(|choice| choice.selected)
    }

    /// Projects this snapshot's witness observation into an [`AgentReading`].
    pub fn to_agent_reading(&self) -> AgentReading {
        AgentReading {
            agent: self.agent.clone(),
            status: self.agent_status,
            rule: self.rule.clone(),
            blocker_visible: self.blocker_visible,
            session: None,
            seq: 0,
            manifest: None,
        }
    }

    /// Detected agent runtime if any.
    pub fn agent(&self) -> Option<&str> {
        self.agent.as_deref()
    }

    /// Observed coarse agent status.
    pub const fn agent_status(&self) -> AgentStatus {
        self.agent_status
    }

    /// Matching witness rule name if a rule matched.
    pub fn rule(&self) -> Option<&str> {
        self.rule.as_deref()
    }

    /// Whether a visible blocker/dialog was detected on screen.
    pub const fn blocker_visible(&self) -> bool {
        self.blocker_visible
    }

    /// Parsed interactive menu/prompt choices detected on screen.
    pub fn choices(&self) -> &[TuiChoice] {
        &self.choices
    }

    /// Deterministic 64-bit FNV-1a snapshot digest covering screen structure, fidelity, and choices.
    pub const fn snapshot_hash(&self) -> u64 {
        self.snapshot_hash
    }

    /// Typed optimistic pre-flight guard token derived from [`Self::snapshot_hash`].
    pub const fn guard(&self) -> ScreenGuard {
        ScreenGuard(self.snapshot_hash)
    }

    /// Dialog-scoped optimistic pre-flight guard token (`StyledVt` fidelity with
    pub fn dialog_guard(&self) -> Option<ScreenGuard> {
        let styled_lines = self.styled_lines()?;
        let (top, bottom) = self.bordered_dialog_span()?;
        let mut h = Fnv::new();
        h.str("spawn_dialog_guard_v1");
        h.bytes(&[u8::from(self.blocker_visible)]);
        h.opt_str(self.rule.as_deref());
        h.usize(bottom - top + 1);
        for idx in top..=bottom {
            h.usize(idx.saturating_sub(top));
            if let Some(styled) = styled_lines.get(idx) {
                h.str(styled);
            }
            if let Some(plain) = self.plain_lines.get(idx) {
                h.str(plain);
            }
        }
        h.usize(self.choices.len());
        for choice in &self.choices {
            h.usize(choice.line_index.saturating_sub(top));
            h.bytes(&[choice.index.unwrap_or(0), u8::from(choice.selected)]);
            h.str(&choice.label);
        }
        Some(ScreenGuard(h.0))
    }

    /// Anchored plain-text dialog lines excluding transient external chrome.
    pub fn dialog_plain_lines(&self) -> Vec<&str> {
        if let Some((top, bottom)) = self.bordered_dialog_span() {
            return (top..=bottom)
                .filter_map(|idx| self.plain_lines.get(idx).map(String::as_str))
                .filter(|line| !line.trim().is_empty())
                .collect();
        }
        if let Some((anchor_start, anchor_end)) = self.dialog_anchors() {
            let mut indices = collect_borderless(&self.plain_lines, (0..anchor_start).rev(), 8);
            indices.reverse();
            indices.extend((anchor_start..=anchor_end).filter(|&idx| {
                self.plain_lines
                    .get(idx)
                    .is_some_and(|line| !line.trim().is_empty())
            }));
            indices.extend(collect_borderless(
                &self.plain_lines,
                (anchor_end + 1)..self.plain_lines.len(),
                4,
            ));
            return indices
                .into_iter()
                .filter_map(|idx| self.plain_lines.get(idx).map(String::as_str))
                .collect();
        }
        if self.blocker_visible {
            let non_chrome: Vec<&str> = self
                .plain_lines
                .iter()
                .map(String::as_str)
                .filter(|line| !line.trim().is_empty() && !is_status_chrome_line(line))
                .collect();
            return non_chrome[non_chrome.len().saturating_sub(8)..].to_vec();
        }
        Vec::new()
    }

    fn dialog_anchors(&self) -> Option<(usize, usize)> {
        let total = self.plain_lines.len();
        if total == 0 {
            return None;
        }
        if let (Some(min_c), Some(max_c)) = (
            self.choices.iter().map(|c| c.line_index).min(),
            self.choices.iter().map(|c| c.line_index).max(),
        ) {
            return Some((min_c.min(total - 1), max_c.min(total - 1)));
        }
        find_unnumbered_dialog_anchors(&self.plain_lines)
    }

    fn bordered_dialog_span(&self) -> Option<(usize, usize)> {
        let (anchor_start, anchor_end) = self.dialog_anchors()?;
        find_bordered_dialog_span(&self.plain_lines, anchor_start, anchor_end)
    }

    /// Returns `true` when visual selection state is reliably observable for guarded writes.
    pub const fn selection_observable(&self) -> bool {
        matches!(self.fidelity, SnapshotFidelity::StyledVt { .. })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TuiSnapshotWire<'a> {
    address: Cow<'a, str>,
    cols: u16,
    rows: u16,
    live_state: Cow<'a, TerminalLiveState>,
    title: Option<Cow<'a, str>>,
    fidelity: Cow<'a, SnapshotFidelity>,
    plain_lines: Cow<'a, [String]>,
    agent: Option<Cow<'a, str>>,
    agent_status: AgentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_phase: Option<AgentPhase>,
    rule: Option<Cow<'a, str>>,
    blocker_visible: bool,
    choices: Cow<'a, [TuiChoice]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    t3_json: Option<Cow<'a, str>>,
    guard: ScreenGuard,
    snapshot_hash: u64,
}

impl Serialize for TuiSnapshot {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let wire = TuiSnapshotWire {
            address: Cow::Borrowed(&self.address),
            cols: self.cols,
            rows: self.rows,
            live_state: Cow::Borrowed(&self.live_state),
            title: self.title.as_deref().map(Cow::Borrowed),
            fidelity: Cow::Borrowed(&self.fidelity),
            plain_lines: Cow::Borrowed(&self.plain_lines),
            agent: self.agent.as_deref().map(Cow::Borrowed),
            agent_status: self.agent_status,
            agent_phase: self.agent_phase,
            rule: self.rule.as_deref().map(Cow::Borrowed),
            blocker_visible: self.blocker_visible,
            choices: Cow::Borrowed(&self.choices),
            t3_json: self.t3_json.as_deref().map(Cow::Borrowed),
            guard: self.guard(),
            snapshot_hash: self.snapshot_hash,
        };
        wire.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for TuiSnapshot {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = TuiSnapshotWire::deserialize(deserializer)?;
        let snap = Self {
            address: wire.address.into_owned(),
            cols: wire.cols,
            rows: wire.rows,
            live_state: wire.live_state.into_owned(),
            title: wire.title.map(Cow::into_owned),
            fidelity: wire.fidelity.into_owned(),
            plain_lines: wire.plain_lines.into_owned(),
            agent: wire.agent.map(Cow::into_owned),
            agent_status: wire.agent_status,
            agent_phase: wire.agent_phase,
            rule: wire.rule.map(Cow::into_owned),
            blocker_visible: wire.blocker_visible,
            choices: wire.choices.into_owned(),
            t3_json: wire.t3_json.map(Cow::into_owned),
            snapshot_hash: wire.snapshot_hash,
        };
        let recomputed = hash_snapshot_parts(&snap);
        if wire.snapshot_hash != recomputed || wire.guard.as_u64() != recomputed {
            return Err(DeError::custom(format!(
                "invalid TuiSnapshot: guard/snapshot_hash ({} / {:#018x}) does not match computed {recomputed:#018x}",
                wire.guard, wire.snapshot_hash
            )));
        }
        Ok(snap)
    }
}

fn clean_plain_line(raw: &str) -> String {
    strip_ansi(raw)
        .chars()
        .filter(|ch| !ch.is_control() && !is_display_format_control(*ch))
        .collect()
}

const ASCII_SPINNER_STATUS_VERBS: [&str; 9] = [
    "thinking",
    "working",
    "running",
    "loading",
    "waiting",
    "tokenizing",
    "generating",
    "reading",
    "streaming",
];

const GLYPH_STATUS_VERBS: [&str; 14] = [
    "thinking",
    "working",
    "running",
    "loading",
    "waiting",
    "tokenizing",
    "generating",
    "streaming",
    "brewing",
    "churning",
    "pondering",
    "elapsed",
    "status",
    "timer",
];

const EXPLICIT_STATUS_PREFIXES: [&str; 22] = [
    "status:",
    "timer:",
    "elapsed:",
    "elapsed ",
    "working (",
    "working…",
    "working...",
    "thinking (",
    "thinking…",
    "thinking...",
    "running (",
    "running…",
    "running...",
    "loading (",
    "loading…",
    "loading...",
    "waiting (",
    "waiting…",
    "waiting...",
    "tokenizing (",
    "generating (",
    "streaming (",
];

fn starts_with_spinner_glyph(trimmed: &str) -> bool {
    trimmed.chars().next().is_some_and(|ch| {
        ('\u{2801}'..='\u{28ff}').contains(&ch)
            || matches!(
                ch,
                '◐' | '◓' | '◑' | '◒' | '◴' | '◷' | '◶' | '◵' | '⏳' | '⌛'
            )
    })
}

fn starts_with_status_word(text: &str, verbs: &[&str]) -> bool {
    verbs.iter().any(|verb| {
        text.strip_prefix(verb).is_some_and(|after| {
            after
                .chars()
                .next()
                .is_none_or(|ch| !ch.is_ascii_alphanumeric())
        })
    })
}

fn starts_with_ascii_spinner_status(lower: &str) -> bool {
    ['/', '|', '\\', '-'].into_iter().any(|prefix| {
        lower.strip_prefix(prefix).is_some_and(|rest| {
            rest.starts_with(char::is_whitespace)
                && starts_with_status_word(rest.trim_start(), &ASCII_SPINNER_STATUS_VERBS)
        })
    })
}

/// Returns `true` when `raw` matches a transient spinner, elapsed-timer, or
pub fn is_status_chrome_line(raw: &str) -> bool {
    let clean = clean_plain_line(raw);
    let trimmed = clean.trim();
    if trimmed.is_empty() || parse_numbered_choice(trimmed).is_some() {
        return false;
    }
    if starts_with_spinner_glyph(trimmed) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("enter to confirm")
        || lower.starts_with("yes, i trust")
        || lower.starts_with("no, exit")
    {
        return false;
    }
    if starts_with_ascii_spinner_status(&lower)
        || lower.starts_with("[status]")
        || lower.starts_with("esc to cancel")
        || lower.starts_with("esc to interrupt")
    {
        return true;
    }
    has_explicit_status_timer(&lower)
}

fn has_explicit_status_timer(lower: &str) -> bool {
    let leading_tui_glyph = ['✻', '✶', '✳', '✢', '•', '⏺'].into_iter().any(|glyph| {
        lower.strip_prefix(glyph).is_some_and(|rest| {
            rest.starts_with(char::is_whitespace)
                && starts_with_status_word(rest.trim_start(), &GLYPH_STATUS_VERBS)
        })
    });
    let explicit_header = leading_tui_glyph
        || EXPLICIT_STATUS_PREFIXES
            .iter()
            .any(|prefix| lower.starts_with(prefix));
    if !explicit_header {
        return false;
    }
    let has_clock = lower
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != ':')
        .any(|tok| {
            let parts: Vec<&str> = tok.split(':').collect();
            (parts.len() == 2 || parts.len() == 3)
                && parts
                    .iter()
                    .all(|part| part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit()))
        });
    let has_seconds = lower
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|tok| {
            tok.strip_suffix('s').is_some_and(|digits| {
                (1..=4).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
            })
        });
    has_clock || has_seconds
}

fn is_dialog_border_line(raw: &str) -> bool {
    if raw.starts_with(char::is_whitespace) {
        return false;
    }
    let trimmed = raw.trim_end();
    let mut horizontal_bars = 0usize;
    trimmed.chars().all(|ch| match ch {
        '─' | '━' | '═' => {
            horizontal_bars += 1;
            true
        }
        '╭' | '╮' | '└' | '┘' | '┌' | '┐' | '╰' | '╯' => true,
        _ => false,
    }) && horizontal_bars >= 3
}

fn find_bordered_dialog_span(
    plain_lines: &[String],
    anchor_start: usize,
    anchor_end: usize,
) -> Option<(usize, usize)> {
    let borders: Vec<usize> = (0..plain_lines.len())
        .filter(|&idx| is_dialog_border_line(&plain_lines[idx]))
        .collect();
    let tops: Vec<usize> = borders
        .iter()
        .copied()
        .filter(|&idx| idx < anchor_start)
        .collect();
    let bottoms: Vec<usize> = borders
        .iter()
        .copied()
        .filter(|&idx| idx > anchor_end)
        .collect();

    for top in tops {
        let first_interior = ((top + 1)..anchor_start)
            .map(|i| plain_lines[i].trim())
            .find(|line| !line.is_empty());
        if first_interior.is_some_and(is_status_chrome_line) {
            continue;
        }
        for &bottom in &bottoms {
            let last_interior = ((anchor_end + 1)..bottom)
                .rev()
                .map(|i| plain_lines[i].trim())
                .find(|line| !line.is_empty());
            if last_interior.is_some_and(is_status_chrome_line) {
                continue;
            }
            return Some((top, bottom));
        }
    }
    None
}

fn collect_borderless(
    plain_lines: &[String],
    indices: impl IntoIterator<Item = usize>,
    max_non_empty: usize,
) -> Vec<usize> {
    let (mut collected, mut non_empty, mut blanks) = (Vec::new(), 0usize, 0usize);
    for idx in indices {
        let raw = &plain_lines[idx];
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            blanks += 1;
            if blanks > 1 {
                break;
            }
            continue;
        }
        if is_dialog_border_line(raw) {
            collected.push(idx);
            break;
        }
        if is_status_chrome_line(trimmed) {
            continue;
        }
        blanks = 0;
        collected.push(idx);
        non_empty += 1;
        if non_empty >= max_non_empty {
            break;
        }
    }
    collected
}

fn find_unnumbered_dialog_anchors(plain_lines: &[String]) -> Option<(usize, usize)> {
    let trust_matches: Vec<usize> = plain_lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            if is_status_chrome_line(line) {
                return None;
            }
            let lower = line.to_ascii_lowercase();
            let is_trust = [
                "do you trust",
                "quick safety check:",
                "accessing workspace:",
                "yes, i trust",
                "no, exit",
                "enter y/n",
            ]
            .iter()
            .any(|needle| lower.contains(needle));
            is_trust.then_some(idx)
        })
        .collect();
    if let (Some(&first), Some(&last)) = (trust_matches.first(), trust_matches.last()) {
        return Some((first, last));
    }
    let footer_idx = plain_lines
        .iter()
        .enumerate()
        .rev()
        .find_map(|(idx, line)| {
            if is_status_chrome_line(line) {
                return None;
            }
            let lower = line.to_ascii_lowercase();
            let is_footer = [
                "select with numbers [",
                "enter to confirm",
                "tab amend",
                "esc skip",
            ]
            .iter()
            .any(|needle| lower.contains(needle))
                || (lower.contains("navigate") && lower.contains("esc"));
            is_footer.then_some(idx)
        })?;
    Some((footer_idx, footer_idx))
}

fn parse_herdr_first_paint(raw_vt: &str) -> (Vec<String>, Option<CursorPos>, bool) {
    let paint_end = ["\x1b[?9001h", "\x1b[?9001l"]
        .into_iter()
        .filter_map(|marker| raw_vt.find(marker))
        .min()
        .unwrap_or(raw_vt.len());
    let prefix = &raw_vt[..paint_end];
    let (body, alt_screen) = extract_screen_body(prefix);
    let cursor = extract_last_cup(body);
    let mut styled_lines: Vec<String> = body.lines().map(canonicalize_styled_line).collect();
    while styled_lines
        .last()
        .is_some_and(|line| clean_plain_line(line).is_empty() && !line_has_non_reset_sgr(line))
    {
        styled_lines.pop();
    }
    (styled_lines, cursor, alt_screen)
}

fn extract_screen_body(prefix: &str) -> (&str, bool) {
    for alt_marker in ["\x1b[?1049h\x1b[!p", "\x1b[?1049h"] {
        if let Some(pos) = prefix.rfind(alt_marker) {
            return (&prefix[pos + alt_marker.len()..], true);
        }
    }
    if let Some(pos) = prefix.rfind("\x1b[H\x1b[2J") {
        return (&prefix[pos + 7..], false);
    }
    (prefix, false)
}

fn extract_last_cup(body: &str) -> Option<CursorPos> {
    let bytes = body.as_bytes();
    let mut i = 0usize;
    let mut last: Option<CursorPos> = None;
    while i + 2 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b'[' {
            let start = i + 2;
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b';') {
                end += 1;
            }
            if end < bytes.len()
                && bytes[end] == b'H'
                && let Some((row_s, col_s)) = body[start..end].split_once(';')
                && !row_s.is_empty()
                && !col_s.is_empty()
                && let (Ok(r), Ok(c)) = (row_s.parse::<u16>(), col_s.parse::<u16>())
            {
                last = Some(CursorPos {
                    row: r.saturating_sub(1),
                    col: c.saturating_sub(1),
                });
            }
            i = end + 1;
        } else {
            i += 1;
        }
    }
    last
}

fn canonicalize_styled_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    scan_ansi(raw, |ev| match ev {
        AnsiEvent::Sgr(params) => {
            if crate::screen::is_valid_sgr_params(params) {
                out.push_str("\x1b[");
                out.push_str(params);
                out.push('m');
            }
        }
        AnsiEvent::Char(ch) if ch != '\r' && !ch.is_control() => out.push(ch),
        AnsiEvent::Char(_) => {}
    });
    out
}

fn line_has_non_reset_sgr(line: &str) -> bool {
    let mut idx = 0usize;
    while let Some(rel) = line[idx..].find("\x1b[") {
        let start = idx + rel + 2;
        if let Some(end_rel) = line[start..].find('m') {
            let params = &line[start..start + end_rel];
            if !params.is_empty() && params != "0" {
                return true;
            }
            idx = start + end_rel + 1;
        } else {
            break;
        }
    }
    false
}

fn parse_tui_choices_from_lines(lines: &[String]) -> Vec<TuiChoice> {
    let mut choices = Vec::new();
    let mut inverse = false;
    for (line_index, raw_line) in lines.iter().enumerate() {
        let has_reverse_video = line_has_reverse_video_text(raw_line, &mut inverse);
        let plain = clean_plain_line(raw_line);
        let trimmed = plain.trim();
        if trimmed.is_empty() {
            continue;
        }
        let prefix = strip_selection_marker(trimmed);
        if let Some((index, rest)) = parse_numbered_choice(prefix.rest) {
            if !rest.is_empty() {
                choices.push(TuiChoice {
                    index: Some(index),
                    label: rest.to_string(),
                    selected: prefix.dedicated_glyph || prefix.gt_marker || has_reverse_video,
                    line_index,
                });
            }
        } else if prefix.dedicated_glyph
            && !prefix.rest.is_empty()
            && !prefix.rest.ends_with("(ctrl+o to expand)")
        {
            choices.push(TuiChoice {
                index: None,
                label: prefix.rest.to_string(),
                selected: true,
                line_index,
            });
        }
    }
    if choices
        .iter()
        .filter(|choice| choice.index.is_none())
        .count()
        > 1
    {
        choices.retain(|choice| choice.index.is_some());
    }
    choices
}

fn line_has_reverse_video_text(raw_line: &str, inverse: &mut bool) -> bool {
    let mut saw_inverse_text = false;
    scan_ansi(raw_line, |ev| match ev {
        AnsiEvent::Sgr(params) => sgr_updates_inverse(params, inverse),
        AnsiEvent::Char(ch) if *inverse && !ch.is_whitespace() && !ch.is_control() => {
            saw_inverse_text = true;
        }
        AnsiEvent::Char(_) => {}
    });
    saw_inverse_text
}

fn sgr_updates_inverse(params: &str, inverse: &mut bool) {
    if params.is_empty() {
        *inverse = false;
        return;
    }
    let mut iter = params.split(';');
    while let Some(code) = iter.next() {
        match code {
            "" | "0" | "27" => *inverse = false,
            "7" => *inverse = true,
            "38" | "48" | "58" => match iter.next() {
                Some("5") => {
                    let _ = iter.next();
                }
                Some("2") => {
                    let _ = (iter.next(), iter.next(), iter.next());
                }
                _ => {}
            },
            _ => {}
        }
    }
}

struct SelectionPrefix<'a> {
    dedicated_glyph: bool,
    gt_marker: bool,
    rest: &'a str,
}

fn strip_selection_marker(trimmed: &str) -> SelectionPrefix<'_> {
    for marker in ["❯", "▸", "▶", "●", "[*]"] {
        if let Some(rest) = trimmed.strip_prefix(marker) {
            return SelectionPrefix {
                dedicated_glyph: true,
                gt_marker: false,
                rest: rest.trim_start(),
            };
        }
    }
    if let Some(rest) = trimmed.strip_prefix('>') {
        return SelectionPrefix {
            dedicated_glyph: false,
            gt_marker: true,
            rest: rest.trim_start(),
        };
    }
    SelectionPrefix {
        dedicated_glyph: false,
        gt_marker: false,
        rest: trimmed,
    }
}

fn parse_numbered_choice(text: &str) -> Option<(u8, &str)> {
    if let Some(rest) = text.strip_prefix('[') {
        let digit = rest.as_bytes().first().copied()?;
        if (b'1'..=b'9').contains(&digit) && rest.as_bytes().get(1) == Some(&b']') {
            return Some((digit - b'0', rest[2..].trim_start()));
        }
        return None;
    }
    let first = text.as_bytes().first().copied()?;
    if !(b'1'..=b'9').contains(&first) {
        return None;
    }
    let sep = text.as_bytes().get(1).copied()?;
    if sep == b'.' || sep == b')' {
        let after = &text[2..];
        if after.starts_with(char::is_whitespace) {
            return Some((first - b'0', after.trim_start()));
        }
    }
    None
}

struct Fnv(u64);

impl Fnv {
    const fn new() -> Self {
        Self(crate::server_error::FNV1A64_BASIS)
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.0 = crate::server_error::fnv1a64_from(self.0, bytes);
    }

    fn u64(&mut self, value: u64) {
        self.bytes(&value.to_le_bytes());
    }

    fn usize(&mut self, value: usize) {
        self.u64(u64::try_from(value).unwrap_or(u64::MAX));
    }

    fn str(&mut self, value: &str) {
        self.usize(value.len());
        self.bytes(value.as_bytes());
    }

    fn opt_str(&mut self, value: Option<&str>) {
        match value {
            Some(text) => {
                self.bytes(&[1]);
                self.str(text);
            }
            None => self.bytes(&[0]),
        }
    }

    fn str_slice(&mut self, lines: &[String]) {
        self.usize(lines.len());
        for line in lines {
            self.str(line);
        }
    }
}

fn hash_snapshot_parts(snap: &TuiSnapshot) -> u64 {
    let mut h = Fnv::new();
    h.str("spawn_tui_snapshot_v2");
    h.str("address");
    h.str(&snap.address);
    h.u64(u64::from(snap.cols));
    h.u64(u64::from(snap.rows));
    h.str("live_state");
    hash_live_state(&mut h, &snap.live_state);
    h.str("title");
    h.opt_str(snap.title.as_deref());
    h.str("fidelity");
    hash_fidelity(&mut h, &snap.fidelity);
    h.str("plain_lines");
    h.str_slice(&snap.plain_lines);
    h.str("agent");
    h.opt_str(snap.agent.as_deref());
    h.str("agent_status");
    h.bytes(&[match snap.agent_status {
        AgentStatus::Idle => 1,
        AgentStatus::Working => 2,
        AgentStatus::Blocked => 3,
        AgentStatus::Unknown => 4,
    }]);
    h.str("agent_phase");
    h.bytes(&[match snap.agent_phase {
        None => 0,
        Some(AgentPhase::Working) => 1,
        Some(AgentPhase::WaitingInput) => 2,
        Some(AgentPhase::WaitingApproval) => 3,
        Some(AgentPhase::RateLimited) => 4,
        Some(AgentPhase::Idle) => 5,
        Some(AgentPhase::Error) => 6,
        Some(AgentPhase::Unknown) => 7,
    }]);
    h.str("rule");
    h.opt_str(snap.rule.as_deref());
    h.str("blocker_visible");
    h.bytes(&[u8::from(snap.blocker_visible)]);
    h.str("choices");
    h.usize(snap.choices.len());
    for choice in &snap.choices {
        match choice.index {
            Some(idx) => h.bytes(&[1, idx]),
            None => h.bytes(&[0]),
        }
        h.str(&choice.label);
        h.bytes(&[u8::from(choice.selected)]);
        h.usize(choice.line_index);
    }
    h.str("t3_json");
    h.opt_str(snap.t3_json.as_deref());
    h.0
}

fn hash_live_state(h: &mut Fnv, state: &TerminalLiveState) {
    match state {
        TerminalLiveState::Live { pid } => {
            h.bytes(&[1]);
            match pid {
                Some(p) => {
                    h.bytes(&[1]);
                    h.u64(u64::from(*p));
                }
                None => h.bytes(&[0]),
            }
        }
        TerminalLiveState::Exited { cause } => {
            h.bytes(&[0]);
            match cause {
                ExitCause::Code { code } => {
                    h.bytes(&[1]);
                    h.bytes(&code.to_le_bytes());
                }
                ExitCause::Signal { signal } => {
                    h.bytes(&[2]);
                    h.bytes(&signal.to_le_bytes());
                }
                ExitCause::Lost { reason } => {
                    h.bytes(&[3]);
                    h.opt_str(reason.as_deref());
                }
            }
        }
    }
}

fn hash_fidelity(h: &mut Fnv, fidelity: &SnapshotFidelity) {
    match fidelity {
        SnapshotFidelity::StyledVt {
            cursor,
            alt_screen,
            styled_lines,
        } => {
            h.bytes(&[1, u8::from(*alt_screen)]);
            match cursor {
                Some(pos) => {
                    h.bytes(&[1]);
                    h.u64(u64::from(pos.row));
                    h.u64(u64::from(pos.col));
                }
                None => h.bytes(&[0]),
            }
            h.str_slice(styled_lines);
        }
        SnapshotFidelity::PlainTextOnly {
            read_mode,
            complete,
            why,
        } => {
            h.bytes(&[0, u8::from(*complete)]);
            match read_mode {
                ReadMode::Screen {} => h.bytes(&[1]),
                ReadMode::History {} => h.bytes(&[2]),
                ReadMode::Stitched {} => h.bytes(&[3]),
                ReadMode::Other { detail } => {
                    h.bytes(&[4]);
                    h.str(detail);
                }
            }
            h.opt_str(why.as_deref());
        }
    }
}

/// Optional status precondition paired with [`SendPolicy::OnlyIf`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusPrecondition {
    /// Require the agent status to equal `"idle"` (`if = "idle"`).
    Idle,
    /// Require the agent status to equal `"working"` (`if = "working"`).
    Working,
}

/// Non-contradictory delivery precondition passed to `terminal.send`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SendPolicy {
    /// Send unless the agent status is currently `blocked`.
    WhenUnblocked {},
    /// Deliver even when the agent reports `blocked` (`force = true`).
    ForceEvenIfBlocked {},
    /// Require an optimistic pre-flight [`ScreenGuard`] (and optional status precondition).
    OnlyIf {
        /// Optimistic pre-flight screen digest required before sending.
        expected_guard: ScreenGuard,
        /// Optional status precondition (`"idle"` or `"working"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<StatusPrecondition>,
    },
    /// Require the agent status to equal `"idle"` (`if = "idle"`, `force = false`).
    OnlyIfIdle {},
    /// Require the agent status to equal `"working"` (`if = "working"`, `force = false`).
    OnlyIfWorking {},
}

impl Default for SendPolicy {
    fn default() -> Self {
        Self::WhenUnblocked {}
    }
}

impl SendPolicy {
    /// Optimistic pre-flight guard required by this policy (`Some` only for [`Self::OnlyIf`]).
    pub const fn expected_guard(self) -> Option<ScreenGuard> {
        match self {
            Self::OnlyIf { expected_guard, .. } => Some(expected_guard),
            Self::WhenUnblocked {}
            | Self::ForceEvenIfBlocked {}
            | Self::OnlyIfIdle {}
            | Self::OnlyIfWorking {} => None,
        }
    }

    /// Returns `(force, if_param)` wire parameters for `herdr-core` `terminal.send`.
    pub const fn to_herdr_params(self) -> (bool, Option<&'static str>) {
        match self {
            Self::WhenUnblocked {} | Self::OnlyIf { status: None, .. } => (false, None),
            Self::ForceEvenIfBlocked {} => (true, None),
            Self::OnlyIf {
                status: Some(StatusPrecondition::Idle),
                ..
            }
            | Self::OnlyIfIdle {} => (false, Some("idle")),
            Self::OnlyIf {
                status: Some(StatusPrecondition::Working),
                ..
            }
            | Self::OnlyIfWorking {} => (false, Some("working")),
        }
    }
}

/// Declarative action executed against a live terminal via `HerdrGlobalClient::execute`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum TuiAction {
    /// Submit pasted text + Enter, governed strictly by [`SendPolicy`].
    SendText {
        /// Text to paste and submit.
        text: String,
        /// Delivery policy (excludes contradictory `force=true` + `expected_guard`/`only_if`).
        #[serde(default)]
        policy: SendPolicy,
        /// Optional wait timeout in milliseconds once text is sent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_timeout_ms: Option<u64>,
    },
    /// Send a non-empty sequence of VT key chords in a single `terminal.keys` RPC.
    SendKeys {
        /// Non-empty validated sequence of VT key chords.
        keys: KeyChordSequence,
        /// Optional optimistic pre-flight guard token (checked before sending).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_guard: Option<ScreenGuard>,
    },
    /// Interrupt the foreground program (`terminal.interrupt`).
    Interrupt {
        /// Optional observation timeout in milliseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    /// Event-driven wait until the terminal leaves `working` or emits matching output.
    WaitSettled {
        /// Optional previously observed turn counter for fast-path skip.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_turn: Option<u64>,
        /// Optional plain-text substring trigger in subsequent terminal output.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_contains: Option<String>,
        /// Wait timeout in milliseconds.
        timeout_ms: u64,
    },
    /// Answer a pending T3 Code runtime request (approval or user input question).
    RespondRequest {
        /// Pending runtime request identifier.
        request_id: String,
        /// Optional approval decision (`accept`, `acceptForSession`, `acceptAlways`, `decline`, `cancel`, `dismiss`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<String>,
        /// Optional feedback accompanying a decision.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
        /// Answers keyed by question identifier for `user_input` requests.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        answers: BTreeMap<String, RespondAnswerValue>,
    },
}

/// Typed outcome returned by `HerdrGlobalClient::execute`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome_kind", rename_all = "snake_case")]
pub enum TuiActionOutcome {
    /// Text was submitted through `terminal.send`.
    TextSent {
        /// Current OSC 7501 status word if reported.
        status: Option<String>,
        /// Terminal turn counter after send.
        turn: u64,
        /// Whether `terminal.send` reported that a turn started.
        started: Option<bool>,
    },
    /// Key chords were delivered through a single `terminal.keys` RPC.
    KeysSent {
        /// Current OSC 7501 status word if reported.
        status: Option<String>,
        /// Terminal turn counter after keys delivery.
        turn: u64,
    },
    /// Foreground program interrupt report.
    Interrupted(InterruptReport),
    /// Event-driven wait result.
    Waited(WaitOutcome),
    /// Runtime request response report (`terminal.respond`).
    RequestResponded {
        /// Runtime request identifier answered.
        request_id: String,
        /// Outcome word (`"responded"`, `"dismissed"`).
        outcome: String,
    },
}

/// Result classification returned by `herdr-core` `terminal.interrupt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum InterruptOutcome {
    /// Program left `working` or returned to its prompt.
    Stopped {},
    /// Process exited as a result of interrupting.
    Exited {},
    /// Program remained `working` past the observation window.
    StillWorking {},
    /// Program explicitly does not report status (`"unknown"` on wire).
    Unreported {},
    /// Unrecognized future `outcome` value preserved verbatim.
    Other {
        /// Raw `outcome` value preserved verbatim.
        raw: String,
    },
}

impl InterruptOutcome {
    /// Parses Herdr's `InterruptResult::outcome` wire string.
    pub fn parse(raw: &str) -> Self {
        match raw {
            "stopped" => Self::Stopped {},
            "exited" => Self::Exited {},
            "still_working" => Self::StillWorking {},
            "unknown" => Self::Unreported {},
            other => Self::Other {
                raw: other.to_string(),
            },
        }
    }
}

/// Typed outcome of a `terminal.interrupt` RPC call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterruptReport {
    /// Classified outcome of the interrupt.
    pub outcome: InterruptOutcome,
    /// Key spec actually sent by Herdr (`"esc"` or `"ctrl+c"`).
    pub key_sent: Option<String>,
}

/// Closed cause explaining why [`WaitOutcome`] completed, carrying variant-only payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WaitReason {
    /// Status transitioned out of `working` (for example `idle`, `done`, `blocked`, `error`).
    Status {},
    /// Terminal process exited.
    Exit {
        /// Mutually exclusive exit cause.
        cause: ExitCause,
    },
    /// Output produced during the wait matched the requested substring.
    Output {},
    /// Timeout expired before settling (`ended() == false`).
    Timeout {},
    /// Terminal never transitioned to `working` after a tracked send (`ended() == false`).
    NotStarted {},
    /// Child-wait aggregation returned (`--children`).
    Children {},
    /// Wait woke early because another caller messaged the terminal (`ended() == false`).
    Message {
        /// Sender address when reported.
        from: Option<String>,
    },
    /// Unrecognized future `reason` value preserved verbatim with its wire `ended` flag.
    Other {
        /// Raw `reason` string from Herdr.
        raw: String,
        /// Whether Herdr reported the wait as settled (`ended`).
        ended: bool,
    },
}

impl WaitReason {
    /// Whether this reason represents a settled completion (`true`) or an unsettled wakeup (`false`).
    pub const fn ended(&self) -> bool {
        match self {
            Self::Status {} | Self::Exit { .. } | Self::Output {} | Self::Children {} => true,
            Self::Timeout {} | Self::NotStarted {} | Self::Message { .. } => false,
            Self::Other { ended, .. } => *ended,
        }
    }

    /// Parses Herdr's wire `WaitResult` fields into a non-contradictory [`WaitReason`].
    pub fn from_herdr(
        raw: &str,
        wire_ended: bool,
        exit_code: Option<i32>,
        signal: Option<i32>,
        from: Option<String>,
    ) -> Result<Self, String> {
        let parsed = match raw {
            "status" => Self::Status {},
            "exit" => Self::Exit {
                cause: ExitCause::from_herdr(exit_code, signal, None)?,
            },
            "output" => Self::Output {},
            "timeout" => Self::Timeout {},
            "not_started" => Self::NotStarted {},
            "children" => Self::Children {},
            "message" => Self::Message { from },
            other => Self::Other {
                raw: other.to_string(),
                ended: wire_ended,
            },
        };
        if !matches!(parsed, Self::Other { .. }) && parsed.ended() != wire_ended {
            return Err(format!(
                "contradictory Herdr wait result: reason={raw:?} implies ended={}, got ended={wire_ended}",
                parsed.ended()
            ));
        }
        Ok(parsed)
    }
}

/// Typed result of an event-driven `terminal.wait` call with `ended()` derived from `reason`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitOutcome {
    /// Terminal address reported by Herdr.
    pub terminal: String,
    /// Structured wait completion cause (carrying any exit cause or message sender).
    pub reason: WaitReason,
    /// Current OSC 7501 status word if reported.
    pub status: Option<String>,
    /// Terminal turn counter when the wait returned.
    pub turn: u64,
}

impl WaitOutcome {
    /// True if settled; false on `Timeout`, `Message`, or `NotStarted`.
    pub const fn ended(&self) -> bool {
        self.reason.ended()
    }
}

impl Serialize for AgentStatus {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let word = match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Unknown => "unknown",
        };
        serializer.serialize_str(word)
    }
}

impl<'de> Deserialize<'de> for AgentStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let word = String::deserialize(deserializer)?;
        Ok(Self::from_herdr(&word))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        canonicalize_styled_line, extract_screen_preview, sanitize_screen_preview, sanitize_title,
    };

    #[test]
    fn display_format_controls_are_stripped_from_title_and_preview() {
        assert_eq!(sanitize_title("safe\u{202e}txt.exe"), "safetxt.exe");
        assert_eq!(
            sanitize_title("a\u{200b}\u{2066}b\u{202a}c\u{2069}d\u{061c}\u{200e}\u{200f}\u{feff}e"),
            "abcde"
        );
        assert_eq!(
            extract_screen_preview("safe\u{202e}txt.exe\n\u{2066}ok\u{200b}\n"),
            Some(vec!["safetxt.exe".to_string(), "ok".to_string()])
        );
        assert_eq!(
            sanitize_screen_preview(&["x\u{202d}y\u{feff}z".to_string()]),
            Some(vec!["xyz".to_string()])
        );
    }

    #[test]
    fn canonicalize_styled_line_drops_malformed_sgr_controls() {
        assert_eq!(
            canonicalize_styled_line("x\x1b[31\x1b\x07my\x1b[32mz\x1b[0m"),
            "xy\x1b[32mz\x1b[0m"
        );
    }
}
