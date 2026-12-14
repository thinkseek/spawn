//! Dashboard serve cache watermark across board-input tables.

use crate::PostgresStore;

/// Newest change watermark of each board input (all zero when empty).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ServeWatermark {
    /// Newest `session_seq` of `session_control`.
    pub control_seq: i64,
    /// Newest `spawn_events.id` excluding high-rate worker events.
    pub session_events_max_id: i64,
    /// `max(spawn_attention_triage.at_ms)`.
    pub triage_max_ms: i64,
    /// `max(mission_feature_maps.updated_at_ms)`.
    pub feature_maps_max_ms: i64,
    /// `max(mission_feature_attestations.at_ms)`.
    pub attestations_max_ms: i64,
    /// `max(mission_feature_runtime_probes.observed_at_ms)`.
    pub runtime_probes_max_ms: i64,
    /// Newest beat, spec, or degradation timestamp across nodes.
    pub node_state_max_ms: i64,
}

const SERVE_WATERMARK: &str = "select
  coalesce((select session_seq from spawn_events where session_id = 'session_control'
             order by session_seq desc limit 1), 0),
  coalesce((select id from spawn_events
             where event_name not in ('agent.observed', 'model.usage', 'model.call',
                                      'tool.started', 'tool.completed', 'assistant.text', 'thinking.text')
             order by id desc limit 1), 0),
  coalesce((select max(at_ms) from spawn_attention_triage), 0),
  coalesce((select max(updated_at_ms) from mission_feature_maps), 0),
  coalesce((select max(at_ms) from mission_feature_attestations), 0),
  coalesce((select max(observed_at_ms) from mission_feature_runtime_probes), 0),
  coalesce((select max(greatest(coalesce(last_beat_ms, 0), coalesce(spec_at_ms, 0),
                                coalesce(degraded_at_ms, 0))) from spawn_node_state), 0)";

impl PostgresStore {
    /// Read the current [`ServeWatermark`].
    pub fn serve_watermark(&self) -> Result<ServeWatermark, String> {
        let row = self
            .query_one(SERVE_WATERMARK, &[])
            .map_err(|e| e.to_string())?;
        Ok(ServeWatermark {
            control_seq: row.get(0),
            session_events_max_id: row.get(1),
            triage_max_ms: row.get(2),
            feature_maps_max_ms: row.get(3),
            attestations_max_ms: row.get(4),
            runtime_probes_max_ms: row.get(5),
            node_state_max_ms: row.get(6),
        })
    }
}
