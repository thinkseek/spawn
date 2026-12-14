#![cfg(test)]

use serde_json::json;

use super::{
    Declared, Native, fallback_specs, mission, parse_mapping, parse_mapping_declared, read_mapping,
    specs_for,
};

#[test]
fn feature_mapping_validation_declared_provenance_and_fallback() {
    let good = json!({"features": [
        {"id": "fm", "title": "Feature map", "summary": "caps",
         "sources": [
            {"kind": "objective", "objective": 488},
            {"kind": "issue", "ref": "63", "title": "map", "url": "https://github.com/thinkseek/spawn/issues/63"},
            {"kind": "deploy", "event": 123}
         ]}
    ]});
    let specs = parse_mapping(&good, 4).unwrap();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].objectives, vec![488]);
    assert!(parse_mapping_declared(&good, 4, &Declared::none()).is_ok());

    let dup = json!({"features": [
        {"id": "a", "title": "A", "sources": [{"kind": "objective", "objective": 1}]},
        {"id": "b", "title": "B", "sources": [{"kind": "objective", "objective": 1}]}
    ]});
    assert!(parse_mapping(&dup, 4).is_err());
    let bad_url = json!({"features": [
        {"id": "a", "title": "A", "sources": [{"kind": "issue", "ref": "1", "url": "javascript:alert(1)"}]}
    ]});
    assert!(parse_mapping(&bad_url, 4).is_err());

    let m = mission();
    let fb_specs = fallback_specs(&m);
    assert!(!fb_specs.is_empty());
    let (sf, _, _) = specs_for(&m);
    assert!(!sf.is_empty());
    assert!(read_mapping(std::path::Path::new("/nonexistent/features.json"), 4).is_err());
    let _ = std::any::type_name::<Native>();
}
