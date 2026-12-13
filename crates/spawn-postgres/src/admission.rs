//! PostgreSQL persistence for unified dispatch admission policies, relaxation
//! grants, atomic concurrent budget reservations, and sanitized audit logs (#734).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::admission::{
    DispatchEntry, GrantRelaxation, GrantScope, PolicyLayer, RelaxationGrant, sanitize_audit_value,
    sanitize_text, usd_to_micro_usd,
};
use spawn_core::port::StoreError;

use crate::PostgresStore;

/// Authoritative accounting snapshot for one budget account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetAccountSummary {
    /// Account identifier.
    pub account_id: String,
    /// Provider name (e.g. `anthropic`, `openai`, `google`).
    pub provider: String,
    /// Billing mode (`subscription`, `paid`, or `free`).
    pub billing_kind: String,
    /// Live authorization status (`active`, `revoked`, `expired`, `unavailable`).
    pub status: String,
    /// Optional status reason.
    #[serde(default)]
    pub status_reason: Option<String>,
    /// Shared quota pool identifier, when applicable.
    #[serde(default)]
    pub pool_id: Option<String>,
    /// Total verified budget ceiling in microdollars.
    #[serde(default)]
    pub budget_micro_usd: Option<i64>,
    /// Whether the budget figure has been verified.
    pub budget_verified: bool,
    /// Confirmed spent microdollars.
    pub spent_micro_usd: i64,
    /// Unconfirmed timed-out microdollars held committed.
    pub committed_micro_usd: i64,
    /// Active in-flight reserved microdollars.
    pub in_flight_reserved_micro_usd: i64,
    /// Remaining unencumbered microdollars (`None` if budget is unset).
    #[serde(default)]
    pub available_micro_usd: Option<i64>,
    /// Last update timestamp in Unix milliseconds.
    pub updated_at_ms: i64,
}

/// Parameters for an atomic concurrent budget reservation (`spawn_budget_reserve`).
#[derive(Debug, Clone)]
pub struct BudgetReserveRequest {
    /// Unique reservation identifier.
    pub reservation_id: String,
    /// Caller idempotency key deduplicating retries.
    pub idempotency_key: String,
    /// Target budget account identifier.
    pub account_id: String,
    /// Optional mission identifier for daily project cap enforcement.
    pub mission_id: Option<i64>,
    /// Optional task identifier.
    pub task_id: Option<i64>,
    /// Optional execution identifier.
    pub execution_id: Option<String>,
    /// Optional relaxation grant consumed by this reservation.
    pub grant_id: Option<String>,
    /// Maximum spend reserved in microdollars (must be `> 0`).
    pub reserved_micro_usd: i64,
    /// Optional intersected account budget cap in microdollars.
    pub effective_account_cap_micro_usd: Option<i64>,
    /// Optional intersected mission daily cap in microdollars.
    pub project_daily_cap_micro_usd: Option<i64>,
    /// UTC start of the current day in Unix milliseconds.
    pub day_start_ms: i64,
    /// Reservation TTL in milliseconds.
    pub ttl_ms: i64,
}

/// Result of [`PostgresStore::budget_reserve`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum BudgetReserveOutcome {
    /// Budget was atomically reserved (or replayed idempotently).
    Admitted {
        /// Reservation identifier.
        reservation_id: String,
        /// True when replayed via `idempotency_key`.
        idempotent: bool,
        /// Post-reservation account accounting snapshot.
        accounting: BudgetAccountSummary,
    },
    /// Reservation was atomically refused without consuming budget or grant uses.
    Denied {
        /// Stable denial code.
        code: String,
        /// Sanitized refusal reason.
        reason: String,
        /// Account accounting snapshot, when the account exists.
        accounting: Option<BudgetAccountSummary>,
    },
}

/// Result of [`PostgresStore::budget_mark_outbound`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum OutboundMarkOutcome {
    /// Reservation is still valid and marked as dispatched outbound.
    Ready {
        /// Reservation identifier.
        reservation_id: String,
        /// Account accounting snapshot.
        accounting: BudgetAccountSummary,
    },
    /// Mid-flight revocation/expiry/state change blocked outbound execution.
    Blocked {
        /// Stable refusal code.
        code: String,
        /// Sanitized refusal reason.
        reason: String,
        /// Account accounting snapshot, when available.
        accounting: Option<BudgetAccountSummary>,
    },
}

/// Parameters for creating one sanitized audit record in `spawn_dispatch_audit`.
#[derive(Debug, Clone)]
pub struct DispatchAuditRecord {
    /// Dispatch entry point (`initial`, `redispatch`, `fallback`, `automation`).
    pub entry_point: String,
    /// Admission verdict (`allow`, `wait`, `deny`).
    pub decision: String,
    /// Stable reason code.
    pub reason_code: String,
    /// Human-readable reason (redacted before persistence).
    pub reason_text: String,
    /// Mission identifier, if any.
    pub mission_id: Option<i64>,
    /// Task identifier, if any.
    pub task_id: Option<i64>,
    /// Session identifier, if any.
    pub session_id: Option<String>,
    /// Execution identifier, if any.
    pub execution_id: Option<String>,
    /// Calling principal.
    pub principal: String,
    /// Candidate engine.
    pub engine: String,
    /// Candidate model, if any.
    pub model: Option<String>,
    /// Candidate account identifier, if any.
    pub account_id: Option<String>,
    /// Billing kind (`subscription`, `paid`, `free`).
    pub billing_kind: String,
    /// Grant identifier, if any.
    pub grant_id: Option<String>,
    /// Reservation identifier, if any.
    pub reservation_id: Option<String>,
    /// Maximum spend bound in microdollars, if paid.
    pub max_spend_micro_usd: Option<i64>,
    /// Effective policy JSON snapshot (redacted before persistence).
    pub effective_policy: Value,
    /// Additional structured evidence (redacted before persistence).
    pub evidence: Value,
}

/// Persisted sanitized audit row read back from `spawn_dispatch_audit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchAuditEntry {
    /// Audit row id.
    pub id: i64,
    /// Timestamp in Unix milliseconds.
    pub at_ms: i64,
    /// Dispatch entry point.
    pub entry_point: String,
    /// Verdict (`allow`, `wait`, `deny`).
    pub decision: String,
    /// Reason code.
    pub reason_code: String,
    /// Sanitized reason text.
    pub reason_text: String,
    /// Mission id.
    pub mission_id: Option<i64>,
    /// Task id.
    pub task_id: Option<i64>,
    /// Session id.
    pub session_id: Option<String>,
    /// Execution id.
    pub execution_id: Option<String>,
    /// Calling principal.
    pub principal: String,
    /// Candidate engine.
    pub engine: String,
    /// Candidate model.
    pub model: Option<String>,
    /// Candidate account.
    pub account_id: Option<String>,
    /// Billing kind.
    pub billing_kind: String,
    /// Grant id.
    pub grant_id: Option<String>,
    /// Reservation id.
    pub reservation_id: Option<String>,
    /// Max spend bound in microdollars.
    pub max_spend_micro_usd: Option<i64>,
    /// Sanitized effective policy snapshot.
    pub effective_policy: Value,
    /// Sanitized evidence payload.
    pub evidence: Value,
}

/// Upsert input for [`PostgresStore::budget_account_upsert`].
#[derive(Debug, Clone)]
pub struct BudgetAccountUpsert<'a> {
    /// Unique account identifier.
    pub account_id: &'a str,
    /// Provider name.
    pub provider: &'a str,
    /// Billing kind (`subscription`, `paid`, or `free`).
    pub billing_kind: &'a str,
    /// Account status (`active`, `revoked`, `expired`, or `unavailable`).
    pub status: &'a str,
    /// Optional status reason (redacted before write).
    pub status_reason: Option<&'a str>,
    /// Optional total budget ceiling in microdollars.
    pub budget_micro_usd: Option<i64>,
    /// Whether the budget balance is verified.
    pub budget_verified: bool,
    /// Optional shared quota pool identifier.
    pub pool_id: Option<&'a str>,
}

/// Parameters for [`PostgresStore::dispatch_grant_issue`].
#[derive(Debug, Clone)]
pub struct GrantIssueParams<'a> {
    /// Unique grant identifier.
    pub grant_id: &'a str,
    /// Principal issuing the grant (`owner` or `admin`).
    pub issued_by: &'a str,
    /// Operator reason (redacted before persistence).
    pub reason: &'a str,
    /// Grant scope constraints.
    pub scope: &'a GrantScope,
    /// Specific relaxations granted.
    pub relaxation: &'a GrantRelaxation,
    /// Maximum uses (`>= 1`).
    pub max_uses: i32,
    /// Mandatory expiry timestamp in Unix milliseconds.
    pub expires_at_ms: i64,
}

fn decode_json<T: serde::de::DeserializeOwned>(value: Value, what: &str) -> Result<T, StoreError> {
    serde_json::from_value(value).map_err(|error| StoreError::Corrupt(format!("{what}: {error}")))
}

fn encode_json<T: Serialize>(value: &T, what: &str) -> Result<Value, StoreError> {
    serde_json::to_value(value).map_err(|error| StoreError::Rejected(format!("{what}: {error}")))
}

impl PostgresStore {
    /// Current database clock in Unix milliseconds (`spawn_now_ms()`).
    pub fn db_now_ms(&self) -> Result<i64, StoreError> {
        Ok(self.query_one("select spawn_now_ms()", &[])?.get(0))
    }

    /// Set the global (`scope_kind="global"`, `scope_id="default"`) or project
    /// (`scope_kind="project"`, `scope_id="<mission_id>"`) dispatch admission policy.
    pub fn dispatch_policy_set(
        &self,
        scope_kind: &str,
        scope_id: &str,
        policy: &PolicyLayer,
        by: &str,
    ) -> Result<Value, StoreError> {
        let mut policy_json = encode_json(policy, "policy")?;
        sanitize_audit_value(&mut policy_json);
        let row = self.query_one(
            "select spawn_dispatch_policy_set($1, $2, $3, $4)",
            &[&scope_kind, &scope_id, &policy_json, &by],
        )?;
        Ok(row.get(0))
    }

    /// Read one stored policy layer (`None` if unset).
    pub fn dispatch_policy_get(
        &self,
        scope_kind: &str,
        scope_id: &str,
    ) -> Result<Option<PolicyLayer>, StoreError> {
        let rows = self.query(
            "select policy from spawn_dispatch_policies where scope_kind = $1 and scope_id = $2",
            &[&scope_kind, &scope_id],
        )?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let raw: Value = row.get(0);
        Ok(Some(decode_json(raw, "dispatch policy")?))
    }

    /// Read global default policy, project policy for `mission_id`, and any
    /// existing `mission_missions.budget ->> 'daily_usd'` (converted to microdollars)
    /// so project daily spend caps automatically intersect with existing mission budgets.
    pub fn dispatch_policies_for_mission(
        &self,
        mission_id: Option<i64>,
    ) -> Result<(PolicyLayer, PolicyLayer, Option<i64>), StoreError> {
        let global = self
            .dispatch_policy_get("global", "default")?
            .unwrap_or_default();
        let Some(mid) = mission_id else {
            return Ok((global, PolicyLayer::default(), None));
        };
        let mut project = self
            .dispatch_policy_get("project", &mid.to_string())?
            .unwrap_or_default();
        let mission_daily_usd: Option<f64> = self
            .query(
                "select (budget ->> 'daily_usd')::double precision
                   from mission_missions
                  where id = $1 and budget ? 'daily_usd'",
                &[&mid],
            )?
            .first()
            .and_then(|row| row.get(0));
        let mission_daily_micro = mission_daily_usd
            .and_then(|usd| usd_to_micro_usd(usd).ok())
            .filter(|&micro| micro >= 0);
        if let Some(daily_micro) = mission_daily_micro {
            project.max_project_daily_micro_usd = Some(
                project
                    .max_project_daily_micro_usd
                    .map_or(daily_micro, |existing| existing.min(daily_micro)),
            );
        }
        Ok((global, project, mission_daily_micro))
    }

    /// Issue an explicit authorized relaxation grant with scope, use cap, and expiry.
    pub fn dispatch_grant_issue(
        &self,
        params: &GrantIssueParams<'_>,
    ) -> Result<RelaxationGrant, StoreError> {
        let mut scope_json = encode_json(params.scope, "grant scope")?;
        let mut relax_json = encode_json(params.relaxation, "grant relaxation")?;
        sanitize_audit_value(&mut scope_json);
        sanitize_audit_value(&mut relax_json);
        let reason = sanitize_text(params.reason);
        let row = self.query_one(
            "select spawn_dispatch_grant_issue($1, $2, $3, $4, $5, $6, $7)",
            &[
                &params.grant_id,
                &params.issued_by,
                &reason,
                &scope_json,
                &relax_json,
                &params.max_uses,
                &params.expires_at_ms,
            ],
        )?;
        decode_json(row.get(0), "relaxation grant")
    }

    /// Revoke a relaxation grant immediately; subsequent admission and pre-outbound
    /// re-validations will reject it.
    pub fn dispatch_grant_revoke(
        &self,
        grant_id: &str,
        revoked_by: &str,
        reason: &str,
    ) -> Result<RelaxationGrant, StoreError> {
        let clean_reason = sanitize_text(reason);
        let row = self.query_one(
            "select spawn_dispatch_grant_revoke($1, $2, $3)",
            &[&grant_id, &revoked_by, &clean_reason],
        )?;
        decode_json(row.get(0), "revoked grant")
    }

    /// Fetch a relaxation grant by id (`None` if absent).
    pub fn dispatch_grant_get(
        &self,
        grant_id: &str,
    ) -> Result<Option<RelaxationGrant>, StoreError> {
        let rows = self.query(
            "select jsonb_build_object(
                'grant_id', grant_id,
                'issued_by', issued_by,
                'reason', reason,
                'scope', scope,
                'relaxation', relaxation,
                'max_uses', max_uses,
                'uses_consumed', uses_consumed,
                'created_at_ms', created_at_ms,
                'expires_at_ms', expires_at_ms,
                'revoked_at_ms', revoked_at_ms,
                'revoked_by', revoked_by
             ) from spawn_dispatch_grants where grant_id = $1",
            &[&grant_id],
        )?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        Ok(Some(decode_json(row.get(0), "relaxation grant")?))
    }

    /// Find the newest active (unrevoked, unexpired, remaining uses) relaxation
    /// grant matching the given dispatch coordinates.
    pub fn dispatch_grant_active_for(
        &self,
        mission_id: Option<i64>,
        task_id: Option<i64>,
        account_id: Option<&str>,
        model: Option<&str>,
        entry: DispatchEntry,
    ) -> Result<Option<RelaxationGrant>, StoreError> {
        let rows = self.query(
            "select jsonb_build_object(
                'grant_id', grant_id,
                'issued_by', issued_by,
                'reason', reason,
                'scope', scope,
                'relaxation', relaxation,
                'max_uses', max_uses,
                'uses_consumed', uses_consumed,
                'created_at_ms', created_at_ms,
                'expires_at_ms', expires_at_ms,
                'revoked_at_ms', revoked_at_ms,
                'revoked_by', revoked_by
             )
               from spawn_dispatch_grants
              where revoked_at_ms is null
                and expires_at_ms > spawn_now_ms()
                and uses_consumed < max_uses
              order by created_at_ms desc
              limit 64",
            &[],
        )?;
        let entry_name = entry.as_str();
        for row in rows {
            let grant: RelaxationGrant = decode_json(row.get(0), "active grant")?;
            if let Some(m) = grant.scope.mission_id
                && mission_id != Some(m)
            {
                continue;
            }
            if let Some(t) = grant.scope.task_id
                && task_id != Some(t)
            {
                continue;
            }
            if let Some(a) = grant.scope.account_id.as_deref()
                && account_id != Some(a)
            {
                continue;
            }
            if let Some(md) = grant.scope.model.as_deref()
                && model != Some(md)
            {
                continue;
            }
            if let Some(entries) = &grant.scope.entry_points
                && !entries.contains(entry_name)
            {
                continue;
            }
            return Ok(Some(grant));
        }
        Ok(None)
    }

    /// Upsert a budget/subscription account row and return its live summary.
    pub fn budget_account_upsert(
        &self,
        account: &BudgetAccountUpsert<'_>,
    ) -> Result<BudgetAccountSummary, StoreError> {
        let reason = account.status_reason.map(sanitize_text);
        let row = self.query_one(
            "select spawn_budget_account_upsert($1, $2, $3, $4, $5, $6, $7, $8)",
            &[
                &account.account_id,
                &account.provider,
                &account.billing_kind,
                &account.status,
                &reason,
                &account.budget_micro_usd,
                &account.budget_verified,
                &account.pool_id,
            ],
        )?;
        decode_json(row.get(0), "budget account summary")
    }

    /// Read the authoritative accounting summary for one account (`None` if unknown).
    pub fn budget_account_summary(
        &self,
        account_id: &str,
    ) -> Result<Option<BudgetAccountSummary>, StoreError> {
        let val: Value = self
            .query_one("select spawn_budget_account_summary($1)", &[&account_id])?
            .get(0);
        if val.is_null() {
            return Ok(None);
        }
        Ok(Some(decode_json(val, "budget account summary")?))
    }

    /// Read authoritative accounting summaries for all configured budget accounts
    /// using plain `SELECT` over `spawn_budget_accounts` and `spawn_budget_reservations`
    /// (readable by `spawn_reader`).
    pub fn budget_accounts_list(&self) -> Result<Vec<BudgetAccountSummary>, StoreError> {
        let rows = self.query(
            "select jsonb_build_object(
                'account_id', a.account_id,
                'provider', a.provider,
                'billing_kind', a.billing_kind,
                'status', a.status,
                'status_reason', a.status_reason,
                'pool_id', a.pool_id,
                'budget_micro_usd', a.budget_micro_usd,
                'budget_verified', a.budget_verified,
                'spent_micro_usd', a.base_spent_micro_usd + r.spent,
                'committed_micro_usd', r.committed,
                'in_flight_reserved_micro_usd', r.in_flight,
                'available_micro_usd', case
                    when a.budget_micro_usd is not null then
                        greatest(0::bigint, a.budget_micro_usd - (a.base_spent_micro_usd + r.spent + r.committed + r.in_flight))
                    else null
                end,
                'updated_at_ms', a.updated_at_ms
             )
               from spawn_budget_accounts a
               cross join lateral (
                   select coalesce(sum(case
                              when b.state = 'settled' then b.settled_micro_usd + b.late_debit_micro_usd
                              when b.state = 'timed_out_unconfirmed' then b.late_debit_micro_usd
                              else 0::bigint
                          end), 0::bigint) as spent,
                          coalesce(sum(case
                              when b.state = 'timed_out_unconfirmed' then
                                  greatest(0::bigint, b.reserved_micro_usd - b.late_debit_micro_usd)
                              else 0::bigint
                          end), 0::bigint) as committed,
                          coalesce(sum(case
                              when b.state = 'reserved' then b.reserved_micro_usd
                              else 0::bigint
                          end), 0::bigint) as in_flight
                     from spawn_budget_reservations b
                    where b.account_id = a.account_id
               ) r
              order by a.provider, a.account_id",
            &[],
        )?;
        rows.into_iter()
            .map(|row| decode_json(row.get(0), "budget account summary"))
            .collect()
    }

    /// Atomically reserve budget (and consume 1 grant use when `grant_id` is set)
    /// under serialized row locking (`spawn_budget_reserve`).
    pub fn budget_reserve(
        &self,
        req: &BudgetReserveRequest,
    ) -> Result<BudgetReserveOutcome, StoreError> {
        let val: Value = self
            .query_one(
                "select spawn_budget_reserve($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
                &[
                    &req.reservation_id,
                    &req.idempotency_key,
                    &req.account_id,
                    &req.mission_id,
                    &req.task_id,
                    &req.execution_id,
                    &req.grant_id,
                    &req.reserved_micro_usd,
                    &req.effective_account_cap_micro_usd,
                    &req.project_daily_cap_micro_usd,
                    &req.day_start_ms,
                    &req.ttl_ms,
                ],
            )?
            .get(0);
        let admitted = val
            .get("admitted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if admitted {
            let reservation_id = val
                .get("reservation_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let idempotent = val
                .get("idempotent")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let accounting: BudgetAccountSummary = decode_json(
                val.get("accounting").cloned().unwrap_or(Value::Null),
                "reservation accounting",
            )?;
            Ok(BudgetReserveOutcome::Admitted {
                reservation_id,
                idempotent,
                accounting,
            })
        } else {
            let code = val
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("insufficient_budget")
                .to_string();
            let reason = sanitize_text(
                val.get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("budget reservation denied"),
            );
            let accounting = match val.get("accounting") {
                Some(acct) if !acct.is_null() => {
                    Some(decode_json(acct.clone(), "denied reservation accounting")?)
                }
                _ => None,
            };
            Ok(BudgetReserveOutcome::Denied {
                code,
                reason,
                accounting,
            })
        }
    }

    /// Re-validate grant and account immediately before outbound execution and
    /// mark `outbound_dispatched = true`. If revoked/expired mid-flight before
    /// outbound fires, transitions the reservation to `cancelled_before_outbound`
    /// and returns [`OutboundMarkOutcome::Blocked`].
    pub fn budget_mark_outbound(
        &self,
        reservation_id: &str,
    ) -> Result<OutboundMarkOutcome, StoreError> {
        let val: Value = self
            .query_one("select spawn_budget_mark_outbound($1)", &[&reservation_id])?
            .get(0);
        if val.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let accounting = decode_json(
                val.get("accounting").cloned().unwrap_or(Value::Null),
                "outbound accounting",
            )?;
            Ok(OutboundMarkOutcome::Ready {
                reservation_id: reservation_id.to_string(),
                accounting,
            })
        } else {
            let code = val
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("reservation_not_active")
                .to_string();
            let reason = sanitize_text(
                val.get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("outbound execution blocked"),
            );
            let accounting = match val.get("accounting") {
                Some(acct) if !acct.is_null() => {
                    Some(decode_json(acct.clone(), "blocked outbound accounting")?)
                }
                _ => None,
            };
            Ok(OutboundMarkOutcome::Blocked {
                code,
                reason,
                accounting,
            })
        }
    }

    /// Settle a reservation with an authoritative receipt (deduplicated by `receipt_id`).
    pub fn budget_settle(
        &self,
        reservation_id: &str,
        receipt_id: &str,
        actual_micro_usd: i64,
    ) -> Result<Value, StoreError> {
        Ok(self
            .query_one(
                "select spawn_budget_settle($1, $2, $3)",
                &[&reservation_id, &receipt_id, &actual_micro_usd],
            )?
            .get(0))
    }

    /// Transition an active reservation to `timed_out_unconfirmed`, keeping its
    /// reserved budget encumbered in `committed` so it cannot be double-spent.
    pub fn budget_timeout(&self, reservation_id: &str) -> Result<Value, StoreError> {
        Ok(self
            .query_one("select spawn_budget_timeout($1)", &[&reservation_id])?
            .get(0))
    }

    /// Record a late debit receipt (idempotent by `receipt_id`) on a settled or
    /// timed-out reservation without double-counting or overlapping buckets.
    pub fn budget_late_debit(
        &self,
        reservation_id: &str,
        receipt_id: &str,
        debit_micro_usd: i64,
    ) -> Result<Value, StoreError> {
        Ok(self
            .query_one(
                "select spawn_budget_late_debit($1, $2, $3)",
                &[&reservation_id, &receipt_id, &debit_micro_usd],
            )?
            .get(0))
    }

    /// Cancel an active reservation ONLY when no outbound call was dispatched.
    pub fn budget_cancel_before_outbound(&self, reservation_id: &str) -> Result<Value, StoreError> {
        Ok(self
            .query_one(
                "select spawn_budget_cancel_before_outbound($1)",
                &[&reservation_id],
            )?
            .get(0))
    }

    /// Reconcile active and timed-out budget reservations against completed
    /// executions, folded `spawn_cost_messages` totals, and expired TTLs.
    pub fn budget_reconcile(&self) -> Result<Value, StoreError> {
        Ok(self
            .query_one("select spawn_budget_reconcile()", &[])?
            .get(0))
    }

    /// Resolve the active `(mission_id, task_id, primary_source)` for a worker
    /// session so recovery revival enforces project policy and mission-scoped grants.
    pub fn session_active_mission_context(
        &self,
        session_id: &str,
    ) -> Result<Option<(i64, i64, Option<String>)>, StoreError> {
        let rows = self.query(
            "select t.mission_id, t.id, m.sources ->> 0
               from mission_tasks t
               join mission_missions m on m.id = t.mission_id
              where t.session_id = $1
                and t.state in ('assigned', 'delivered', 'revise')
              order by t.id desc
              limit 1",
            &[&session_id],
        )?;
        Ok(rows.first().map(|row| (row.get(0), row.get(1), row.get(2))))
    }

    /// Read a mission's encumbered/recorded spend for the current UTC day in microdollars.
    pub fn mission_daily_spent_micro_usd(
        &self,
        mission_id: i64,
        day_start_ms: i64,
    ) -> Result<i64, StoreError> {
        let row = self.query_one(
            "select greatest(
                coalesce((select round(sum(coalesce(usd, 0)) * 1000000)::bigint
                            from spawn_cost_messages
                           where mission_id = $1 and at_ms >= $2), 0::bigint),
                coalesce((select sum(case
                                      when state = 'reserved' then reserved_micro_usd
                                      when state = 'timed_out_unconfirmed' then
                                          greatest(reserved_micro_usd, late_debit_micro_usd)
                                      when state = 'settled' then settled_micro_usd + late_debit_micro_usd
                                      else 0::bigint
                                  end)::bigint
                            from spawn_budget_reservations
                           where mission_id = $1 and created_at_ms >= $2), 0::bigint)
            )",
            &[&mission_id, &day_start_ms],
        )?;
        Ok(row.get(0))
    }

    /// Check whether `model` has known pricing rates in `spawn_model_prices` or `builtin_prices`.
    pub fn model_price_known(
        &self,
        builtin_prices: &Value,
        model: &str,
    ) -> Result<bool, StoreError> {
        let row = self.query_one(
            "select spawn_cost_price_lookup(spawn_cost_catalog($1), $2) is not null",
            &[builtin_prices, &model],
        )?;
        Ok(row.get(0))
    }

    /// Persist a sanitized allow/wait/deny admission audit record and return its id.
    pub fn dispatch_audit_record(&self, rec: &DispatchAuditRecord) -> Result<i64, StoreError> {
        let reason_text = sanitize_text(&rec.reason_text);
        let mut effective_policy = rec.effective_policy.clone();
        let mut evidence = rec.evidence.clone();
        sanitize_audit_value(&mut effective_policy);
        sanitize_audit_value(&mut evidence);
        let row = self.query_one(
            "select spawn_dispatch_audit_record(
                $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18
            )",
            &[
                &rec.entry_point,
                &rec.decision,
                &rec.reason_code,
                &reason_text,
                &rec.mission_id,
                &rec.task_id,
                &rec.session_id,
                &rec.execution_id,
                &rec.principal,
                &rec.engine,
                &rec.model,
                &rec.account_id,
                &rec.billing_kind,
                &rec.grant_id,
                &rec.reservation_id,
                &rec.max_spend_micro_usd,
                &effective_policy,
                &evidence,
            ],
        )?;
        Ok(row.get(0))
    }

    /// List recent sanitized dispatch admission audit records (newest first).
    pub fn dispatch_audit_list(
        &self,
        mission_id: Option<i64>,
        task_id: Option<i64>,
        limit: i64,
    ) -> Result<Vec<DispatchAuditEntry>, StoreError> {
        let capped = limit.clamp(1, 500);
        let rows = self.query(
            "select jsonb_build_object(
                'id', id,
                'at_ms', at_ms,
                'entry_point', entry_point,
                'decision', decision,
                'reason_code', reason_code,
                'reason_text', reason_text,
                'mission_id', mission_id,
                'task_id', task_id,
                'session_id', session_id,
                'execution_id', execution_id,
                'principal', principal,
                'engine', engine,
                'model', model,
                'account_id', account_id,
                'billing_kind', billing_kind,
                'grant_id', grant_id,
                'reservation_id', reservation_id,
                'max_spend_micro_usd', max_spend_micro_usd,
                'effective_policy', effective_policy,
                'evidence', evidence
             )
               from spawn_dispatch_audit
              where ($1::bigint is null or mission_id = $1)
                and ($2::bigint is null or task_id = $2)
              order by id desc
              limit $3",
            &[&mission_id, &task_id, &capped],
        )?;
        rows.into_iter()
            .map(|row| decode_json(row.get(0), "dispatch audit entry"))
            .collect()
    }

    /// Convenience JSON summary of global/project policy and recent audit records for a mission.
    pub fn dispatch_policy_snapshot(&self, mission_id: Option<i64>) -> Result<Value, StoreError> {
        let (global, project, mission_daily_micro) =
            self.dispatch_policies_for_mission(mission_id)?;
        let effective =
            spawn_core::admission::resolve_base_policy(&global, &project, &PolicyLayer::default());
        Ok(json!({
            "mission_id": mission_id,
            "global_policy": global,
            "project_policy": project,
            "mission_daily_budget_micro_usd": mission_daily_micro,
            "effective_policy": effective,
        }))
    }
}
