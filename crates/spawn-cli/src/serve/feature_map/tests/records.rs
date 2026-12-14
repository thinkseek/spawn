#![cfg(test)]

use serde_json::{Value, json};

use super::{build, mission};

#[test]
fn feature_map_records_backlog_error_and_native_source_linking() {
    let mut row = mission();
    row["objectives"] = json!([]);
    row["backlog_error"] = json!("read /backlog: No such file or directory");
    let ans = build(&[row], &json!([]), &Value::Null, &json!([]), 0);
    assert_eq!(
        ans["missions"][0]["backlog_error"],
        "read /backlog: No such file or directory"
    );
    assert_eq!(ans["missions"][0]["features"], json!([]));

    let ok = build(&[mission()], &json!([]), &Value::Null, &json!([]), 0);
    assert_eq!(ok["missions"][0]["backlog_error"], Value::Null);
    assert!(!ok["missions"][0]["features"].as_array().unwrap().is_empty());
}
