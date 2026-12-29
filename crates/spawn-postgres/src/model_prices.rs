//! Price registration shared by preset onboarding and standalone price updates.

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::{PostgresStore, retry_store_concurrency};

type PriceRow = (Value, String, i64);

fn price_row(row: &postgres::Row) -> PriceRow {
    (
        row.get::<_, Value>(0),
        row.get::<_, String>(1),
        row.get::<_, i64>(2),
    )
}

/// Price declaration for preset registration or a standalone price update.
pub enum ModelPrice {
    /// Require a price already known to the catalog.
    Lookup {},
    /// Copy the effective rates of another label.
    Like(String),
    /// Dollars per million input, output, cache write, and cache read tokens.
    Rates([f64; 4]),
}

impl PostgresStore {
    /// Validate a grading record without keeping its write, before the price
    /// transaction commits (the validation itself runs in a rolled-back tx).
    fn prevalidate_grading(&self, record: &Value) -> Result<(), StoreError> {
        let db = |error| crate::backend(&error);
        retry_store_concurrency(|| {
            let mut client = self.lock();
            let mut tx = client.transaction().map_err(db)?;
            tx.query_one("select spawn_grading_record($1)", &[record])
                .map_err(db)?;
            tx.rollback().map_err(db)
        })
    }

    /// Restore the price row written before a failed grading transaction when
    /// it still holds exactly the values that transaction wrote.
    fn restore_price(
        &self,
        model: &str,
        prior: Option<&PriceRow>,
        written: &PriceRow,
    ) -> Result<(), StoreError> {
        let db = |error| crate::backend(&error);
        retry_store_concurrency(|| {
            self.in_tx(|tx| {
                tx.batch_execute(
                    "select spawn_lock_migrate_shared(); select pg_advisory_xact_lock(1399957341)",
                )
                .map_err(db)?;
                match prior {
                    Some((rates, source, updated_at_ms)) => tx.execute(
                        "update spawn_model_prices set rates = $2, source = $3, updated_at_ms = $4
                          where model = $1 and rates = $5 and source = $6 and updated_at_ms = $7",
                        &[
                            &model,
                            rates,
                            source,
                            updated_at_ms,
                            &written.0,
                            &written.1,
                            &written.2,
                        ],
                    ),
                    None => tx.execute(
                        "delete from spawn_model_prices
                          where model = $1 and rates = $2 and source = $3 and updated_at_ms = $4",
                        &[&model, &written.0, &written.1, &written.2],
                    ),
                }
                .map_err(db)?;
                Ok(())
            })
        })
    }

    /// Effective model price catalog: builtin/env defaults overlaid by `spawn_model_prices`.
    pub fn cost_catalog(&self, prices: &Value) -> Result<Value, StoreError> {
        self.query_json(
            "select $1::jsonb || coalesce(jsonb_object_agg(model, rates), '{}'::jsonb) from spawn_model_prices",
            &[prices],
        )
    }

    /// Refresh only managed defaults, preserving explicit registrations.
    pub fn cost_seed(&self, builtin: &Value, effective: &Value) -> Result<(), StoreError> {
        let db = |e| crate::backend(&e);
        self.in_migrated_tx(|tx| {
            tx.execute("select pg_advisory_xact_lock(1399957341)", &[])
                .map_err(db)?;
            tx.execute(
                "with removed as (delete from spawn_model_prices
                    where source <> 'registered' and not ($2::jsonb ? model))
                 insert into spawn_model_prices as p (model, rates, source, updated_at_ms)
                 select key, value, case when $1::jsonb -> key = value then 'builtin' else 'override' end,
                        spawn_now_ms()
                   from jsonb_each($2::jsonb)
                 on conflict (model) do update set rates=excluded.rates, source=excluded.source,
                     updated_at_ms=spawn_now_ms()
                   where p.source <> 'registered' and (p.rates,p.source) <> (excluded.rates,excluded.source)",
                &[builtin, effective],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    /// Resolve a registration or set an explicit price, optionally recording a preset and backfilling.
    pub fn cost_price(
        &self,
        prices: &Value,
        model: &str,
        declaration: &ModelPrice,
        preset: Option<&Value>,
    ) -> Result<(Option<i64>, i64), StoreError> {
        let db = |e| crate::backend(&e);
        let grading = preset.map(crate::control_mask::masked);
        if let Some(record) = &grading {
            self.prevalidate_grading(record)?;
        }
        let (count, prior, written) = self.in_tx(|tx| {
            tx.batch_execute(
                "select spawn_lock_migrate_shared(); select pg_advisory_xact_lock(1399957341)",
            )
            .map_err(db)?;
            let mut lookup = |label: &str| {
                tx.query_one("select spawn_cost_price_lookup(spawn_cost_catalog($1),$2)", &[prices, &label])
                    .map_err(db)?.get::<_, Option<Value>>(0)
                    .ok_or_else(|| StoreError::Rejected(format!(
                        "no price for {label}: use spawn cost price set {label} with --price, --price-like or --price-free"
                    )))
            };
            let rates = match declaration {
                ModelPrice::Rates([input, output, write, read]) => serde_json::json!({
                    "input": input, "output": output, "cache_write": write, "cache_read": read
                }),
                ModelPrice::Lookup {} => lookup(model)?,
                ModelPrice::Like(name) => lookup(name)?,
            };
            if matches!(declaration, ModelPrice::Lookup {}) && grading.is_none() {
                return Ok((0, None, None));
            }
            let prior: Option<PriceRow> = tx
                .query_opt(
                    "select rates, source, updated_at_ms from spawn_model_prices where model=$1",
                    &[&model],
                )
                .map_err(db)?
                .map(|row| price_row(&row));
            let explicit = !matches!(declaration, ModelPrice::Lookup {});
            let written = tx
                .query_opt(
                    "insert into spawn_model_prices (model, rates, source, updated_at_ms)
                     select $1, $2, 'registered', spawn_now_ms()
                      where $3 or spawn_cost_price_lookup(spawn_cost_catalog('{}'), $1) is null
                     on conflict (model) do update set rates=excluded.rates, source='registered',
                         updated_at_ms=spawn_now_ms()
                     returning rates, source, updated_at_ms",
                    &[&model, &rates, &explicit],
                )
                .map_err(db)?
                .map(|row| price_row(&row));
            let count: i64 = tx
                .query_one("select spawn_cost_backfill_unpriced($1)", &[prices])
                .map_err(db)?
                .get(0);
            Ok((count, prior, written))
        })?;
        let event: Option<i64> = match grading {
            Some(record) => {
                let graded: Result<i64, StoreError> = retry_store_concurrency(|| {
                    self.in_tx(|tx| {
                        Ok(tx
                            .query_one("select spawn_grading_record($1)", &[&record])
                            .map_err(db)?
                            .get(0))
                    })
                });
                match graded {
                    Ok(event) => Some(event),
                    Err(error) => {
                        if let Some(written) = &written {
                            self.restore_price(model, prior.as_ref(), written).map_err(|rollback| {
                                StoreError::Backend(format!(
                                    "grading failed ({error}) and price rollback failed ({rollback})"
                                ))
                            })?;
                        }
                        return Err(error);
                    }
                }
            }
            None => None,
        };
        Ok((event, count))
    }
}
