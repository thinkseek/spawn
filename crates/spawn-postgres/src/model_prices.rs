//! Price registration shared by preset onboarding and standalone price updates.

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::PostgresStore;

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
        let count: i64 = self.in_tx(|tx| {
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
            if matches!(declaration, ModelPrice::Lookup {}) && preset.is_none() {
                return Ok(0);
            }
            let explicit = !matches!(declaration, ModelPrice::Lookup {});
            tx.execute(
                "insert into spawn_model_prices (model, rates, source, updated_at_ms)
                 select $1, $2, 'registered', spawn_now_ms()
                  where $3 or spawn_cost_price_lookup(spawn_cost_catalog('{}'), $1) is null
                 on conflict (model) do update set rates=excluded.rates, source='registered',
                     updated_at_ms=spawn_now_ms()",
                &[&model, &rates, &explicit],
            )
            .map_err(db)?;
            Ok(tx
                .query_one("select spawn_cost_backfill_unpriced($1)", &[prices])
                .map_err(db)?
                .get(0))
        })?;
        let event: Option<i64> = preset
            .map(|r| {
                self.in_tx(|tx| {
                    Ok(tx
                        .query_one(
                            "select spawn_grading_record($1)",
                            &[&crate::control_mask::masked(r)],
                        )
                        .map_err(db)?
                        .get(0))
                })
            })
            .transpose()?;
        Ok((event, count))
    }
}
