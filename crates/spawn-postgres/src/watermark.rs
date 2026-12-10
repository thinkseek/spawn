//! The serve watermark: the newest row of each table the dashboard's boards
//! fold, read in one query so `spawn serve` can tell a kept answer still
//! holds without computing it again. Every part is an index (or primary
//! key) maximum, or a scan of a small table; none reads the cost tables.

use crate::PostgresStore;

/// The newest change of each board input; all zero on an empty store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ServeWatermark {
    /// `max(spawn_events.id)`.
    pub events_max_id: i64,
    /// `max(spawn_attention_triage.at_ms)`.
    pub triage_max_ms: i64,
    /// `max(mission_feature_maps.updated_at_ms)`.
    pub feature_maps_max_ms: i64,
    /// `max(mission_feature_attestations.at_ms)`.
    pub attestations_max_ms: i64,
    /// The newest beat, spec or degradation of any node.
    pub node_state_max_ms: i64,
}

const SERVE_WATERMARK: &str = "select
  coalesce((select max(id) from spawn_events), 0),
  coalesce((select max(at_ms) from spawn_attention_triage), 0),
  coalesce((select max(updated_at_ms) from mission_feature_maps), 0),
  coalesce((select max(at_ms) from mission_feature_attestations), 0),
  coalesce((select max(greatest(coalesce(last_beat_ms, 0), coalesce(spec_at_ms, 0),
                                coalesce(degraded_at_ms, 0))) from spawn_node_state), 0)";

impl PostgresStore {
    /// The store's [`ServeWatermark`] now.
    ///
    /// # Errors
    ///
    /// The database's error, as text.
    pub fn serve_watermark(&self) -> Result<ServeWatermark, String> {
        let row = self
            .query_one(SERVE_WATERMARK, &[])
            .map_err(|error| error.to_string())?;
        Ok(ServeWatermark {
            events_max_id: row.get(0),
            triage_max_ms: row.get(1),
            feature_maps_max_ms: row.get(2),
            attestations_max_ms: row.get(3),
            node_state_max_ms: row.get(4),
        })
    }
}
