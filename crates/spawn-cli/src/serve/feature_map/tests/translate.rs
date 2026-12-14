#![cfg(test)]

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use super::super::translate::{
    PendingItem, TranslateBackend, TranslateService, TranslatedItem, content_hash,
    parse_llm_response,
};
use crate::config::FeatureTranslateProtocol;

struct MockBackend(HashMap<String, (String, Option<String>)>);
impl TranslateBackend for MockBackend {
    fn translate_batch(&self, items: &[PendingItem]) -> Result<Vec<TranslatedItem>, String> {
        Ok(items
            .iter()
            .filter_map(|i| {
                self.0.get(&i.title).map(|(t, s)| TranslatedItem {
                    key: i.key.clone(),
                    title_zh: t.clone(),
                    summary_zh: s.clone(),
                })
            })
            .collect())
    }
}

#[test]
fn translate_hash_seed_coverage_llm_parse_and_background_cache() {
    let a = content_hash("Serve API", Some("HTTP endpoints"));
    assert_eq!(a.len(), 16);
    assert_eq!(a, content_hash("Serve API", Some("HTTP endpoints")));
    assert_ne!(a, content_hash("Serve API", None));

    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap();
    let reg: Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("docs/feature-map/registry.json")).unwrap(),
    )
    .unwrap();
    let seed = TranslateService::seed_only();
    let missing: Vec<_> = reg["features"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| {
            let title = f["title"].as_str().unwrap_or_default();
            let sum = f["summary"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            seed.get(&content_hash(title, sum))
                .is_none()
                .then(|| f["id"].as_str().unwrap_or_default().to_string())
        })
        .collect();
    assert!(
        missing.is_empty(),
        "seed missing translations for: {missing:?}"
    );

    let parsed = parse_llm_response(
        FeatureTranslateProtocol::OpenAiChat,
        r#"{"choices":[{"message":{"content":"{\"translations\":[{\"key\":\"k1\",\"title_zh\":\"标题\",\"summary_zh\":\"摘要\"}]}"}}]}"#,
    )
    .unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].title_zh, "标题");

    let dir = std::env::temp_dir().join(format!("spawn-tr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let backend = Arc::new(MockBackend(HashMap::from([(
        "Custom Feature".into(),
        ("自定义功能".into(), Some("说明".into())),
    )])));
    let svc = TranslateService::new(Some(dir.join("cache.json")), Some(backend));
    let key = content_hash("Custom Feature", Some("Desc"));
    let mut map = serde_json::json!({"missions": [{"id": 1, "features": [{"id": "f1", "title": "Custom Feature", "summary": "Desc"}]}]});
    svc.enrich_map_response(&mut map);
    assert!(svc.wait_until_idle(Duration::from_secs(3)));
    assert_eq!(svc.get(&key).unwrap().title_zh, "自定义功能");
    let _ = std::fs::remove_dir_all(&dir);
}
