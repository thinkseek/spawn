#![cfg(test)]
#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;

use serde_json::json;
use spawn_postgres::testing::TestSchema;

use crate::deliver::Mounts;
use crate::dispatch::Facts;

use super::{FOLLOW_UPS, MAX_BYTES_PER_AGENT, collect};

fn facts(agent: &str, session: &str) -> Facts {
    serde_json::from_value(json!({
        "agent_id": agent, "session_id": session, "live": true,
    }))
    .unwrap()
}

struct Root(crate::test_scratch::TestScratch);

impl Root {
    fn new(case: &str) -> Self {
        Self(crate::test_scratch::TestScratch::new("qa52-fu", case))
    }

    fn pane(&self, agent: &str) -> PathBuf {
        self.0.join(agent).join(FOLLOW_UPS)
    }

    fn write(&self, agent: &str, name: &str, bytes: &[u8]) {
        let pane = self.pane(agent);
        std::fs::create_dir_all(&pane).unwrap();
        std::fs::write(pane.join(name), bytes).unwrap();
    }
}

#[test]
fn collect_bounds_file_count_and_bytes_per_agent() {
    let schema = TestSchema::new("follow_up_bounds");
    let store = schema.store();
    let root = Root::new("bounds");

    for i in 0..100 {
        root.write("agent_many", &format!("req-{i:03}.json"), b"not json");
    }
    let lines = collect(
        &store,
        &[facts("agent_many", "session_many")],
        &Mounts::of_host(&root.0),
    );
    let joined = lines.join("\n");
    assert!(joined.contains("per-agent limit of 64"), "{joined}");
    let processed = lines
        .iter()
        .filter(|l| l.contains("follow-up: agent_many: req-"))
        .count();
    assert_eq!(processed, 64, "{joined}");
    assert_eq!(
        std::fs::read_dir(root.pane("agent_many")).unwrap().count(),
        36
    );

    let big = vec![b'x'; 40 * 1024];
    for i in 0..64 {
        root.write("agent_big", &format!("big-{i:03}.json"), &big);
    }
    let lines = collect(
        &store,
        &[facts("agent_big", "session_big")],
        &Mounts::of_host(&root.0),
    );
    let joined = lines.join("\n");
    assert!(
        joined.contains(&format!("exceed {MAX_BYTES_PER_AGENT} bytes")),
        "{joined}"
    );
    let retained = lines
        .iter()
        .filter(|l| l.contains("follow-up: agent_big: big-") && l.contains("kept for a later pass"))
        .count();
    assert!(retained > 0, "{joined}");
    assert_eq!(
        std::fs::read_dir(root.pane("agent_big")).unwrap().count(),
        retained
    );
}
