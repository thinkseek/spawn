//! The delivery waits: a failed delivery's retries and their backoff,
//! a pane not ready, and the settings `spawn loop` reads for them.

use spawn_core::bridge::PANE_NOT_READY;

use super::prompts::one_line;
use crate::dispatch::Sent;

/// Retries of a failed delivery, after the first attempt; a failed Stop
/// gets as many ([`crate::dispatch`](mod@crate::dispatch)'s stop pursuit).
pub(crate) const DELIVERY_RETRIES: usize = 3;

/// Wait before the first counted retry of a delivery (the default of
/// `SPAWN_DELIVERY_RETRY_SECS`, [`Waits::retry_ms`]), and of a failed Stop
/// or cancel notice; it doubles with every retry, up to [`RETRY_MAX_MS`].
const RETRY_MS: i64 = 60_000;

/// Wait after the last attempt of a spent first delivery before its
/// re-issue (the default of `SPAWN_REISSUE_AFTER_SECS`,
/// [`Waits::reissue_after_ms`]).
const REISSUE_AFTER_MS: i64 = 5 * 60_000;

/// Wait before a delivery refused because the pane was not ready
/// ([`PANE_NOT_READY`]) is tried again: nothing was typed, and the pane is
/// usually a moment from ready. The default of
/// `SPAWN_DELIVERY_NOT_READY_MS` ([`Waits::not_ready_ms`]).
pub(super) const NOT_READY_RETRY_MS: i64 = 5_000;

/// The shortest `SPAWN_DELIVERY_NOT_READY_MS` taken: below it a typo (`5`)
/// would retry a pane as fast as the loop turns.
const NOT_READY_MIN_MS: i64 = 100;

/// Refusals for a pane not ready that are not counted as failed attempts;
/// past them each counts like any failure, so a pane that never shows its
/// prompt still ends in an escalation.
pub(super) const NOT_READY_FREE: usize = 10;

/// Consecutive `PANE_NOT_READY` refusals before emitting a structured
/// diagnostic/escalation warning.
pub(crate) const NOT_READY_WARN_THRESHOLD: usize = 5;

/// Longest wait between two retries.
pub(super) const RETRY_MAX_MS: i64 = 30 * 60_000;

/// The wait after the `failures`-th failed attempt before the next:
/// [`RETRY_MS`], doubling with each failure, at most [`RETRY_MAX_MS`].
pub(crate) fn retry_wait_ms(failures: usize) -> i64 {
    backoff(RETRY_MS, failures)
}

/// `base_ms` after the first failure, doubling with each one after it, at
/// most [`RETRY_MAX_MS`].
fn backoff(base_ms: i64, failures: usize) -> i64 {
    let doublings = u32::try_from(failures.saturating_sub(1))
        .unwrap_or(u32::MAX)
        .min(20);
    base_ms.saturating_mul(1_i64 << doublings).min(RETRY_MAX_MS)
}

/// Parse `SPAWN_DELIVERY_NOT_READY_MS`, returning the effective interval and an
/// optional warning when the value is invalid or below [`NOT_READY_MIN_MS`].
pub(super) fn parse_not_ready_ms(raw: Option<&str>) -> (i64, Option<String>) {
    let Some(text) = raw else {
        return (NOT_READY_RETRY_MS, None);
    };
    match text.trim().parse::<i64>() {
        Ok(ms) if ms >= NOT_READY_MIN_MS => (ms, None),
        _ => (
            NOT_READY_RETRY_MS,
            Some(format!(
                "SPAWN_DELIVERY_NOT_READY_MS={text:?} is not a whole number of \
                 milliseconds from {NOT_READY_MIN_MS}; using {NOT_READY_RETRY_MS}"
            )),
        ),
    }
}

/// Read `SPAWN_DELIVERY_NOT_READY_MS` from the process environment, falling back
/// to [`NOT_READY_RETRY_MS`] when unset or invalid.
pub(crate) fn env_not_ready_ms() -> i64 {
    let raw = crate::config::env_value("SPAWN_DELIVERY_NOT_READY_MS");
    parse_not_ready_ms(raw.as_deref()).0
}

/// Summary of a trailing streak of consecutive [`PANE_NOT_READY`] refusals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotReadyStreak<'a> {
    pub(crate) consecutive: usize,
    pub(crate) same_cause: usize,
    pub(crate) last_finished_ms: i64,
    pub(crate) last_command_id: Option<i64>,
    pub(crate) last_key: &'a str,
    pub(crate) last_error: &'a str,
    pub(crate) ready_pane_stall: bool,
}

/// Summarize a trailing streak of consecutive [`PANE_NOT_READY`] refusals from
/// oldest-to-newest `sent` items. Returns `None` unless the latest item failed
/// with [`PANE_NOT_READY`].
pub(crate) fn trailing_not_ready_streak<'a>(
    sent: impl DoubleEndedIterator<Item = &'a Sent>,
) -> Option<NotReadyStreak<'a>> {
    let mut consecutive = 0_usize;
    let mut same_cause = 0_usize;
    let mut same_cause_open = true;
    let mut latest: Option<(i64, Option<i64>, &'a str, &'a str)> = None;
    for item in sent.rev() {
        let Some(error) = item
            .error
            .as_deref()
            .filter(|err| item.succeeded == Some(false) && err.contains(PANE_NOT_READY))
        else {
            break;
        };
        consecutive += 1;
        match latest {
            None => {
                latest = Some((
                    item.finished_at_ms.unwrap_or(item.created_at_ms),
                    item.id,
                    item.key.as_str(),
                    error,
                ));
                same_cause = 1;
            }
            Some((_, _, _, first_error)) => {
                if same_cause_open && error.trim() == first_error.trim() {
                    same_cause += 1;
                } else {
                    same_cause_open = false;
                }
            }
        }
    }
    let (last_finished_ms, last_command_id, last_key, last_error) = latest?;
    Some(NotReadyStreak {
        consecutive,
        same_cause,
        last_finished_ms,
        last_command_id,
        last_key,
        last_error,
        ready_pane_stall: last_error.contains("pane state Ready"),
    })
}

/// Format a structured diagnostic warning when `sent` ends in at least
/// [`NOT_READY_WARN_THRESHOLD`] consecutive [`PANE_NOT_READY`] failures.
pub(crate) fn not_ready_streak_diagnostic(session_id: &str, sent: &[&Sent]) -> Option<String> {
    let streak = trailing_not_ready_streak(sent.iter().copied())?;
    (streak.consecutive >= NOT_READY_WARN_THRESHOLD).then(|| {
        format!(
            "warning=pane_not_ready_streak session={session_id} consecutive={} same_cause={} \
             ready_pane_stall={} cause=\"{}\"",
            streak.consecutive,
            streak.same_cause,
            streak.ready_pane_stall,
            one_line(streak.last_error, 200)
        )
    })
}

/// The dispatcher's three delivery waits, settings `spawn loop` reads from
/// its environment ([`Waits::from_env`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// Each is a wait in milliseconds, and the name says the unit: the
// environment's own differ (seconds for two, milliseconds for one).
#[allow(clippy::struct_field_names)]
pub(crate) struct Waits {
    /// Before the first counted retry of a failed delivery
    /// (`SPAWN_DELIVERY_RETRY_SECS`, default 60): it doubles with every
    /// failure, up to [`RETRY_MAX_MS`].
    pub(crate) retry_ms: i64,
    /// After the last attempt of a spent first delivery, before its
    /// re-issue (`SPAWN_REISSUE_AFTER_SECS`, default 300).
    pub(crate) reissue_after_ms: i64,
    /// After a refusal because the pane was not ready, before the next try
    /// (`SPAWN_DELIVERY_NOT_READY_MS`, milliseconds, at least
    /// [`NOT_READY_MIN_MS`], default [`NOT_READY_RETRY_MS`]). It says when,
    /// never how many: [`NOT_READY_FREE`] refusals stay free whatever it is.
    /// The free refusals are counted, not timed, so the grace a pane gets
    /// before refusals count is about `NOT_READY_FREE` times this wait (50 s
    /// at the default, 5 s at 019's 500 ms, 1 s at the floor); a pane slower
    /// than that pays the counted backoff (`SPAWN_DELIVERY_RETRY_SECS`).
    pub(crate) not_ready_ms: i64,
}

impl Default for Waits {
    fn default() -> Self {
        Self {
            retry_ms: RETRY_MS,
            reissue_after_ms: REISSUE_AFTER_MS,
            not_ready_ms: NOT_READY_RETRY_MS,
        }
    }
}

impl Waits {
    /// The waits `spawn loop` reads from its environment, with a warning
    /// for every value that is not a whole number of seconds (its default
    /// holds).
    pub(crate) fn from_env() -> (Self, Vec<String>) {
        Self::read(crate::config::env_value)
    }

    pub(super) fn read(lookup: impl Fn(&str) -> Option<String>) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let mut millis = |name: &str, fallback_ms: i64| match lookup(name) {
            None => fallback_ms,
            Some(text) => {
                if let Ok(secs) = text.trim().parse::<u64>() {
                    i64::try_from(secs)
                        .unwrap_or(i64::MAX)
                        .min(i64::MAX / 1000)
                        .saturating_mul(1000)
                } else {
                    warnings.push(format!(
                        "{name}={text:?} is not a whole number of seconds; using {}",
                        fallback_ms / 1000
                    ));
                    fallback_ms
                }
            }
        };
        let retry_ms = millis("SPAWN_DELIVERY_RETRY_SECS", RETRY_MS);
        let reissue_after_ms = millis("SPAWN_REISSUE_AFTER_SECS", REISSUE_AFTER_MS);
        // In milliseconds: a pane is often ready in well under a second.
        let (not_ready_ms, warning) =
            parse_not_ready_ms(lookup("SPAWN_DELIVERY_NOT_READY_MS").as_deref());
        warnings.extend(warning);
        let waits = Self {
            retry_ms,
            reissue_after_ms,
            not_ready_ms,
        };
        (waits, warnings)
    }

    /// The wait after a delivery's `failures`-th counted failure before
    /// its next retry.
    pub(super) fn retry_wait_ms(&self, failures: usize) -> i64 {
        backoff(self.retry_ms, failures)
    }

    /// Wait after the `refusals`-th `pane not ready` refusal before retrying:
    /// bounded exponential backoff starting at `not_ready_ms` and capped at
    /// `60_000` ms (or `not_ready_ms` when configured higher).
    pub(crate) fn not_ready_wait_ms(&self, refusals: usize) -> i64 {
        let cap = self.not_ready_ms.max(60_000);
        let doublings = u32::try_from(refusals.saturating_sub(1))
            .unwrap_or(u32::MAX)
            .min(10);
        self.not_ready_ms
            .saturating_mul(1_i64 << doublings)
            .min(cap)
    }
}
