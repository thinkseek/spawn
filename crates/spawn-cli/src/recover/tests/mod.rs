#![cfg(test)]

use super::facts::{End, Facts, Stop, StopAction, Turn};
use spawn_core::event::EndCause;

mod auth;
mod boundaries;
mod classify;
mod passes;
mod pending;
mod schedule;
mod settings;
mod stops;

fn end(cause: EndCause, exit_code: Option<i32>, signal: Option<i32>) -> End {
    End {
        event_id: 90,
        ended_at_ms: 2_000,
        cause: cause.into(),
        exit_code,
        signal,
        evidence: None,
    }
}

fn turn(status: Option<i64>, kind: Option<&str>, text: &str) -> Turn {
    Turn {
        event_id: 50,
        at_ms: 1_000_000,
        status,
        error_kind: kind.map(str::to_string),
        text: text.to_string(),
    }
}

fn stop(key: &str, command_id: i64) -> Stop {
    Stop {
        command_id,
        principal: "bb-person".to_string(),
        key: key.to_string(),
        action: StopAction::Stop,
        created_at_ms: 0,
        succeeded: Some(true),
        error: None,
    }
}

/// The facts a cause is told from, with every other fact absent.
fn facts(end: Option<&End>) -> Facts<'_> {
    Facts {
        end,
        ..Facts::default()
    }
}
