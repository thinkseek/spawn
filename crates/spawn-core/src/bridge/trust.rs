//! The engine's startup trust dialog: answered, retried or left to a
//! person.

use std::time::Duration;

use super::active::Active;
use super::input_rules::RESOLVE_PRINCIPAL;
use super::pane::format_pane_tail_excerpt;
use super::prompt_state::{
    MAX_TRUST_GUARD_RETRIES, PromptProgress, TrustAnswer, TrustSlot, trust_answer_key_for,
};
use super::state::{Bridge, Handled};
use super::steps_state::Press;
use crate::command::{Claimed, CommandAction, NamedKey, Outcome, Submission};
use crate::event::CommandStep;
use crate::id::{ExecutionId, IdempotencyKey, Principal};
use crate::port::{KeyGuard, KeySendError, StoreError, TerminalError};
use crate::tui::{KeyChord, KeyChordSequence};

impl Bridge {
    pub(super) fn try_trust_prompt(
        &self,
        claimed: &Claimed,
        active: &Active,
        pane: &str,
        guard: Option<KeyGuard>,
        keys: &[&str],
        progress: &mut PromptProgress,
    ) -> Result<Handled, StoreError> {
        let stabilized = match guard {
            Some(KeyGuard::Dialog(_)) => progress.dialog_guard == guard,
            _ => progress.dialog.as_deref() == Some(pane) && progress.dialog_guard == guard,
        };
        if !stabilized {
            progress.dialog = Some(pane.to_string());
            progress.dialog_guard = guard;
            return Ok(self.prompt_retry(progress));
        }
        match self.answer_trust(claimed, active, keys, guard)? {
            TrustAnswer::Sent => {
                progress.answered_trust = true;
                progress.attempts = 1;
                Ok(self.prompt_retry(progress))
            }
            TrustAnswer::GuardDrifted {
                error,
                durable_retries_spent,
            } => Ok(self.retry_or_fail_trust(&error, durable_retries_spent, progress)),
            TrustAnswer::Failed(err) => Ok(Handled::Finished(Outcome::Failed(format!(
                "answer trust dialog: {err}"
            )))),
        }
    }

    fn retry_or_fail_trust(
        &self,
        error: &KeySendError,
        durable_retries_spent: usize,
        progress: &mut PromptProgress,
    ) -> Handled {
        let next_retries = (progress.trust_guard_retries + 1).max(durable_retries_spent);
        if next_retries <= MAX_TRUST_GUARD_RETRIES {
            progress.trust_guard_retries = next_retries;
            progress.dialog = None;
            progress.dialog_guard = None;
            progress.transient = Some(format!("trust dialog changed before confirmation: {error}"));
            return self.prompt_retry(progress);
        }
        Handled::Finished(Outcome::Failed(format!("answer trust dialog: {error}")))
    }

    /// Pre-flight CAS guard check before recording `CommandStep::Pressing` or
    /// submitting an audited key command, avoiding orphaned commands when the
    /// live screen already drifted before `send_key_chords`.
    fn precheck_trust_guard(
        &self,
        active: &Active,
        expected_guard: Option<KeyGuard>,
    ) -> Result<(), KeySendError> {
        let Some(want) = expected_guard else {
            return Ok(());
        };
        let terminal = active.terminal();
        let snap = self
            .terminals
            .capture_snapshot(&terminal, &active.workspace)?;
        want.verify(&terminal.to_string(), snap.as_ref())
    }

    fn next_trust_slot(
        &self,
        claimed: &Claimed,
        execution: &ExecutionId,
        named: &[NamedKey],
    ) -> Result<TrustSlot, StoreError> {
        let principal = Principal::new(RESOLVE_PRINCIPAL)
            .map_err(|error| StoreError::Backend(error.to_string()))?;
        let mut prior_aborts = 0usize;
        for retry in 0..=MAX_TRUST_GUARD_RETRIES {
            let mut candidate = Vec::with_capacity(named.len());
            for (at, key) in named.iter().enumerate() {
                let idempotency_key =
                    IdempotencyKey::new(trust_answer_key_for(execution, at + 1, retry))
                        .map_err(|error| StoreError::Backend(error.to_string()))?;
                let command_id = self.queue.submit(
                    &principal,
                    &Submission {
                        agent_id: claimed.agent_id.clone(),
                        session_id: claimed.session_id.clone(),
                        idempotency_key,
                        action: CommandAction::Key { key: *key },
                    },
                )?;
                candidate.push(Claimed {
                    command_id,
                    attempt: 0,
                    agent_id: claimed.agent_id.clone(),
                    session_id: claimed.session_id.clone(),
                    principal: RESOLVE_PRINCIPAL.to_string(),
                    created_at_ms: 0,
                    action: serde_json::Value::Null,
                });
            }
            let presses: Vec<Press> = candidate
                .iter()
                .map(|key| self.recorded_steps(key).press)
                .collect();
            if presses.contains(&Press::Aborted) {
                prior_aborts += 1;
                continue;
            }
            if presses.iter().any(|press| *press != Press::Due) {
                return Ok(TrustSlot::AlreadySent);
            }
            return Ok(TrustSlot::Ready {
                prior_aborts,
                audited: candidate,
            });
        }
        Ok(TrustSlot::Exhausted)
    }

    /// The startup trust dialog's answer, audited across restarts: each key is
    /// submitted in retry slots `0..=MAX_TRUST_GUARD_RETRIES` keyed by
    /// [`trust_answer_key_for`], recorded `pressing`, sent together in a single
    /// [`KeyChordSequence`] batch with [`KeyGuard`] CAS, and recorded `pressed`
    /// (or `press_aborted` if retryable CAS drift prevented sending).
    fn answer_trust(
        &self,
        claimed: &Claimed,
        active: &Active,
        keys: &[&str],
        expected_guard: Option<KeyGuard>,
    ) -> Result<TrustAnswer, StoreError> {
        let chords = match KeyChordSequence::from_legacy_keys(keys) {
            Ok(chords) => chords,
            Err(err) => {
                return Ok(TrustAnswer::Failed(
                    TerminalError(format!("invalid trust dialog keys: {err}")).into(),
                ));
            }
        };
        if let Err(err) = self.precheck_trust_guard(active, expected_guard) {
            return Ok(if err.is_guard_retryable() {
                TrustAnswer::GuardDrifted {
                    error: err,
                    durable_retries_spent: 0,
                }
            } else {
                TrustAnswer::Failed(err)
            });
        }
        let named: Option<Vec<NamedKey>> = chords
            .as_slice()
            .iter()
            .map(KeyChord::to_named_key)
            .collect();
        let Some(named) = named else {
            return Ok(
                match self.terminals.send_key_chords(
                    &active.terminal(),
                    &active.workspace,
                    &chords,
                    expected_guard,
                ) {
                    Ok(()) => TrustAnswer::Sent,
                    Err(err) if err.is_guard_retryable() => TrustAnswer::GuardDrifted {
                        error: err,
                        durable_retries_spent: 0,
                    },
                    Err(err) => TrustAnswer::Failed(err),
                },
            );
        };
        let (prior_aborts, audited) = match self.next_trust_slot(
            claimed,
            &active.execution_id,
            &named,
        )? {
            TrustSlot::AlreadySent => return Ok(TrustAnswer::Sent),
            TrustSlot::Exhausted => {
                return Ok(TrustAnswer::Failed(
                    TerminalError(format!(
                        "guard_mismatch: trust dialog drifted across {MAX_TRUST_GUARD_RETRIES} durable retries"
                    ))
                    .into(),
                ));
            }
            TrustSlot::Ready {
                prior_aborts,
                audited,
            } => (prior_aborts, audited),
        };
        for key in &audited {
            self.step(key, Some(&active.execution_id), CommandStep::Pressing, None)?;
        }
        match self.terminals.send_key_chords(
            &active.terminal(),
            &active.workspace,
            &chords,
            expected_guard,
        ) {
            Ok(()) => {
                for key in &audited {
                    self.step(key, Some(&active.execution_id), CommandStep::Pressed, None)?;
                }
                Ok(TrustAnswer::Sent)
            }
            Err(err) if err.is_guard_retryable() => {
                for key in &audited {
                    self.step(
                        key,
                        Some(&active.execution_id),
                        CommandStep::PressAborted,
                        None,
                    )?;
                }
                Ok(TrustAnswer::GuardDrifted {
                    error: err,
                    durable_retries_spent: prior_aborts + 1,
                })
            }
            Err(err) => Ok(TrustAnswer::Failed(err)),
        }
    }

    /// The resumable prompt entry point: one non-blocking readiness step per
    /// claim, with progress kept by `type_prompt` between calls.
    pub(super) fn prompt_step(
        &mut self,
        claimed: &Claimed,
        active: &Active,
        prompt: &str,
    ) -> Result<Handled, StoreError> {
        self.type_prompt(claimed, active, prompt)
    }

    /// Either retain another prompt attempt or produce the wait's established
    /// detailed final failure after the last one.
    pub(super) fn prompt_retry(&self, progress: &PromptProgress) -> Handled {
        if progress.attempts < self.config.ready_attempts {
            let delay = match progress.attempts {
                0..=1 => Duration::from_millis(25),
                2 => Duration::from_millis(50),
                3 => Duration::from_millis(100),
                _ => self.config.ready_interval,
            };
            return Handled::Waiting {
                retry: self.config.ready_interval.min(delay),
            };
        }
        let why = progress
            .transient
            .as_deref()
            .map_or_else(String::new, |why| format!("; last failure {why}"));
        let seen = progress
            .last_pane
            .as_deref()
            .and_then(format_pane_tail_excerpt)
            .map_or_else(String::new, |excerpt| format!("; last pane: {excerpt}"));
        Handled::Finished(Outcome::Failed(format!(
            "pane never became ready, last state {:?}{why}{seen}",
            progress.last_state
        )))
    }
}
