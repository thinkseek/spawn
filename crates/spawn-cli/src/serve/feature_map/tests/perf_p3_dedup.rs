#![cfg(test)]

use serde_json::json;
use spawn_postgres::testing::TestSchema;

use super::read_map;

#[test]
fn feature_map_read_dedups_source_siblings_against_pg() {
    let schema = TestSchema::new("fm_p3_dedup");
    let store = schema.store();
    let m1 = store
        .mission_add("Open", &json!(["/p3/shared.git"]), "human")
        .unwrap();
    let m2 = store
        .mission_add("Sibling", &json!(["/p3/shared.git"]), "human")
        .unwrap();
    assert_ne!(m1, m2);

    let full = read_map(&store, None, 20).unwrap();
    assert_eq!(full["missions"].as_array().unwrap().len(), 2);
    let single = read_map(&store, Some(m1), 20).unwrap();
    assert_eq!(single["missions"].as_array().unwrap().len(), 1);
    assert_eq!(single["missions"][0]["id"], m1);
}
