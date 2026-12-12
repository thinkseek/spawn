//! Reuse projections only at a stable committed frontier. A failed or held
//! watermark always falls back to the ordinary reads.

use std::time::{Duration, Instant};

use spawn_postgres::{IntegrateWatermark, PostgresStore};

use super::{Mission, parse_gated_missions};
use crate::dispatch::digest::{MainPollCache, sync_external_main, sync_external_main_cached};

// Disk repairs, spool availability and retry deadlines need no log append.
const RETRY: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct PassReads {
    missions: Vec<Mission>,
    read_at: Option<(i64, Instant)>,
    upkeep: Option<(IntegrateWatermark, Instant)>,
    main: MainPollCache,
}

impl PassReads {
    pub(super) fn missions(&mut self, store: &PostgresStore) -> Result<(&[Mission], bool), String> {
        let mark = store.integrate_watermark().ok().flatten();
        if let Some((key, now)) = &mark
            && let Some((control, at)) = self.read_at
            && control == key.control
            && at.elapsed() < RETRY
        {
            // Backoff, gate and hold deadlines still use the database clock.
            for mission in &mut self.missions {
                mission.now_ms = Some(*now);
            }
            return Ok((&self.missions, false));
        }
        self.read_at = None;
        self.missions = parse_gated_missions(store.gated_missions().map_err(|e| e.to_string())?)?;
        self.read_at = mark.map(|(key, _)| (key.control, Instant::now()));
        Ok((&self.missions, true))
    }

    pub(super) fn sync_main(&mut self, store: &PostgresStore, lines: &mut Vec<String>) {
        if let Some((control, _)) = self.read_at {
            sync_external_main_cached(store, "integrate", control, &mut self.main, lines);
        } else {
            self.main = MainPollCache::default();
            sync_external_main(store, "integrate", lines);
        }
    }

    // Sample again after landings and external-main sync, which can write
    // records that must reach the planner and remote collector this pass.
    pub(super) fn upkeep_due(&mut self, store: &PostgresStore) -> bool {
        let mark = store.integrate_watermark().ok().flatten();
        if let Some((key, _)) = &mark
            && let Some((last, at)) = &self.upkeep
            && last == key
            && at.elapsed() < RETRY
        {
            return false;
        }
        self.upkeep = mark.map(|(key, _)| (key, Instant::now()));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_passes_reuse_the_projection_but_a_notified_write_refreshes_it() {
        let schema = spawn_postgres::testing::TestSchema::new("integrate_reads");
        let store = schema.store();
        let id = store
            .mission_add("gated", &serde_json::json!(["/source"]), "human")
            .unwrap();
        store
            .mission_configure(id, Some("/g"), "gate", None, None, &[])
            .unwrap();
        let mut cache = PassReads::default();
        assert!(cache.missions(&store).unwrap().1);
        assert!(cache.upkeep_due(&store));
        cache.missions[0].now_ms = Some(0);
        let (missions, fresh) = cache.missions(&store).unwrap();
        assert!(!fresh);
        assert!(missions[0].now_ms.is_some_and(|now| now > 0));
        assert!(!cache.upkeep_due(&store));

        let mut listener = store.listen().unwrap();
        let task = store
            .task_assign(id, "ephemeral", "worker", "brief", "default")
            .unwrap();
        assert!(
            listener
                .hear(Duration::from_secs(2), "")
                .unwrap()
                .event_wake
        );
        let (missions, fresh) = cache.missions(&store).unwrap();
        assert!(fresh);
        assert_eq!(missions[0].tasks[0].id, task);
        assert!(cache.upkeep_due(&store));
        assert!(!cache.upkeep_due(&store));
        cache.upkeep.as_mut().unwrap().1 -= RETRY;
        assert!(cache.upkeep_due(&store));
    }
}
