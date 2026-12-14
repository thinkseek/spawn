//! Controlled commands consumed by compute workers.

use serde::{Deserialize, Serialize};

use crate::event::{ENGINE, ModelProfile};
use crate::id::{AgentId, CommandId, IdempotencyKey, SessionId};

/// Command vocabulary accepted by the SQL gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum CommandAction {
    /// Start a new execution with a fresh native session.
    Start {
        /// Engine to launch: a registered driver's (`claude`, `agy`),
        #[serde(default = "engine", deserialize_with = "claude_only")]
        engine: String,
        /// First prompt.
        prompt: String,
        /// Parent session when this agent works for another agent.
        #[serde(default)]
        parent_session_id: Option<SessionId>,
        /// Where a new branch starts instead of the source's `main`: another
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        /// Models the engine runs on. Unset: the profile the session last
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<ModelProfile>,
        /// The hash of the standing instructions Spawn wrote into `prompt`
        #[serde(default, skip_serializing_if = "Option::is_none")]
        charter: Option<String>,
        /// The model the engine runs, by the engine's own label, for an
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "plain_label"
        )]
        model_label: Option<String>,
    },
    /// Type text into the running Claude session.
    Input {
        /// Text to submit.
        text: String,
        /// What the sender files with this input to find it again (the
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tags: Vec<String>,
    },
    /// Stop the running execution after a final checkpoint. While the
    Stop {},
    /// Stop the running execution, and unmount its workspace even when the
    Discard {},
    /// Press one named key in the running Claude session's terminal: Esc,
    Key {
        /// The key.
        key: NamedKey,
    },
    /// Start a new execution that resumes the latest native session.
    Resume {
        /// Prompt for the resumed session.
        #[serde(default)]
        prompt: Option<String>,
        /// Models the resumed engine runs on. Unset: the profile the session
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<ModelProfile>,
    },
}

/// A key a [`CommandAction::Key`] presses: the closed set a person may send
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NamedKey {
    /// Esc: interrupts a running turn, closes a dialog.
    Escape,
    /// The up arrow.
    Up,
    /// The down arrow.
    Down,
    /// The left arrow.
    Left,
    /// The right arrow.
    Right,
    /// Enter: confirms a dialog's selection.
    Enter,
    /// The y key.
    Y,
    /// The n key.
    N,
    /// The 1 key: the first numbered choice.
    Digit1,
    /// The 2 key: the second numbered choice.
    Digit2,
    /// The 3 key: the third numbered choice.
    Digit3,
    /// The 4 key.
    Digit4,
    /// The 5 key.
    Digit5,
    /// The 6 key.
    Digit6,
    /// The 7 key.
    Digit7,
    /// The 8 key.
    Digit8,
    /// The 9 key.
    Digit9,
}

impl NamedKey {
    /// Every key, in the order the page lists them.
    pub const ALL: [Self; 17] = [
        Self::Escape,
        Self::Up,
        Self::Down,
        Self::Left,
        Self::Right,
        Self::Enter,
        Self::Y,
        Self::N,
        Self::Digit1,
        Self::Digit2,
        Self::Digit3,
        Self::Digit4,
        Self::Digit5,
        Self::Digit6,
        Self::Digit7,
        Self::Digit8,
        Self::Digit9,
    ];

    /// The digit key `n` (1 to 9), none otherwise.
    pub fn digit(n: u8) -> Option<Self> {
        if (1..=9).contains(&n) {
            Self::ALL.get(usize::from(n) + 7).copied()
        } else {
            None
        }
    }

    /// The key's name in an action (`escape`, `up`, ..., `y`, `n`,
    pub fn name(self) -> &'static str {
        match self {
            Self::Escape => "escape",
            Self::Up => "up",
            Self::Down => "down",
            Self::Left => "left",
            Self::Right => "right",
            Self::Enter => "enter",
            Self::Y => "y",
            Self::N => "n",
            Self::Digit1 => "digit1",
            Self::Digit2 => "digit2",
            Self::Digit3 => "digit3",
            Self::Digit4 => "digit4",
            Self::Digit5 => "digit5",
            Self::Digit6 => "digit6",
            Self::Digit7 => "digit7",
            Self::Digit8 => "digit8",
            Self::Digit9 => "digit9",
        }
    }

    /// The key as tmux's `send-keys` names it (a digit is its character,
    pub fn tmux(self) -> &'static str {
        match self {
            Self::Escape => "Escape",
            Self::Up => "Up",
            Self::Down => "Down",
            Self::Left => "Left",
            Self::Right => "Right",
            Self::Enter => "Enter",
            Self::Y => "y",
            Self::N => "n",
            Self::Digit1 => "1",
            Self::Digit2 => "2",
            Self::Digit3 => "3",
            Self::Digit4 => "4",
            Self::Digit5 => "5",
            Self::Digit6 => "6",
            Self::Digit7 => "7",
            Self::Digit8 => "8",
            Self::Digit9 => "9",
        }
    }

    /// The key named `name` (a digit also by its bare character, `1` to
    pub fn from_name(name: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|key| {
                key.name() == name || (key.name().starts_with("digit") && key.tmux() == name)
            })
            .ok_or_else(|| {
                let names: Vec<&str> = Self::ALL.iter().map(|key| key.name()).collect();
                format!("key {name:?} is not one of {}", names.join(", "))
            })
    }
}

impl<'de> Deserialize<'de> for NamedKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Self::from_name(&name).map_err(serde::de::Error::custom)
    }
}

fn engine() -> String {
    ENGINE.to_string()
}

fn claude_only<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let engine = String::deserialize(deserializer)?;
    if crate::driver::driver(&engine).is_some() {
        Ok(engine)
    } else {
        let known: Vec<&str> = crate::driver::drivers()
            .iter()
            .map(|driver| driver.id())
            .collect();
        Err(serde::de::Error::custom(format!(
            "unknown engine {engine}: the engines are {} (Claude Code, {ENGINE}, by default)",
            known.join(", ")
        )))
    }
}

/// Whether `label` may name an engine's model: 1 to 128 characters of
pub fn is_model_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 128
        && !label.starts_with('-')
        && label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '/'))
}

fn plain_label<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let label = Option::<String>::deserialize(deserializer)?;
    match label {
        Some(label) if !is_model_label(&label) => Err(serde::de::Error::custom(format!(
            "model_label {label:?} is not a model label: 1 to 128 letters, digits, '.', '-', \
             '_', ':' or '/', not starting with '-'"
        ))),
        label => Ok(label),
    }
}

/// Command submission as a store receives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submission {
    /// Target agent.
    pub agent_id: AgentId,
    /// Target session.
    pub session_id: SessionId,
    /// Caller key; a repeated key for the same principal returns the first command.
    pub idempotency_key: IdempotencyKey,
    /// Requested action.
    pub action: CommandAction,
}

/// A command leased by one worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claimed {
    /// Command identifier.
    pub command_id: CommandId,
    /// Fencing attempt. A finish with an older attempt is rejected.
    pub attempt: u32,
    /// Target agent.
    pub agent_id: AgentId,
    /// Target session.
    pub session_id: SessionId,
    /// Who submitted the command: an input from outside Spawn's own loops
    pub principal: String,
    /// When the command row was created, in Unix epoch milliseconds (`0` in legacy tests).
    pub created_at_ms: i64,
    /// Raw action as stored. Parse with [`Claimed::action`].
    pub action: serde_json::Value,
}

impl Claimed {
    /// Parse the stored action.
    pub fn action(&self) -> Result<CommandAction, serde_json::Error> {
        serde_json::from_value(self.action.clone())
    }
}

/// Worker result of one command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The command took effect.
    Succeeded,
    /// The command was rejected or failed.
    Failed(String),
    /// The command was auto-cancelled as stale, coalesced, or superseded.
    Cancelled(String),
}
