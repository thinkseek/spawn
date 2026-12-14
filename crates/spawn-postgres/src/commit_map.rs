//! Immutable history-rewrite commit map (`spawn_commit_map`).

use std::collections::HashSet;

use serde_json::Value;
use spawn_core::port::StoreError;

use crate::PostgresStore;

impl PostgresStore {
    pg_methods! {
        /// Translate `commit` through `spawn_commit_now`.
        pub fn commit_now(&self, commit: &str) -> Result<Option<String>, StoreError> {
            query_scalar("select spawn_commit_now($1::text)", &commit)
        }
        /// Number of loaded commit-map pairs.
        pub fn commit_map_size(&self) -> Result<i64, StoreError> {
            query_scalar("select count(*) from spawn_commit_map")
        }
        /// Lookup `old` in `spawn_commit_map`: `None` absent, `Some(None)` dropped, `Some(Some(new))` mapped.
        pub fn commit_map_entry(&self, old: &str) -> Result<Option<Option<String>>, StoreError> {
            query_opt_scalar("select new from spawn_commit_map where old = lower($1::text)", &old)
        }
    }

    /// Load `(old, new)` commit-map pairs once; returns `(count, newly_loaded)`.
    pub fn commit_map_load(
        &self,
        pairs: &[(String, Option<String>)],
    ) -> Result<(i64, bool), StoreError> {
        let before = self.commit_map_size()?;
        let pairs = Value::Array(
            pairs
                .iter()
                .map(|(o, n)| serde_json::json!([o, n]))
                .collect(),
        );
        let loaded: i32 = self.query_scalar("select spawn_commit_map_load($1)", &[&pairs])?;
        Ok((i64::from(loaded), before == 0))
    }

    /// Old commits changed or dropped by the rewrite.
    pub fn commit_map_olds(&self) -> Result<HashSet<String>, StoreError> {
        Ok(self
            .query(
                "select old from spawn_commit_map where new is distinct from old",
                &[],
            )?
            .iter()
            .map(|row| row.get(0))
            .collect())
    }
}
