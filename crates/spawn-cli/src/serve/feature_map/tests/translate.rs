#![cfg(test)]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{FeatureTranslateLlmConfig, FeatureTranslateProtocol, SecretString};

use super::super::translate::{
    HttpTranslateBackend, PendingItem, TranslateBackend, TranslateService, TranslatedItem,
    content_hash, parse_llm_response,
};

struct MockBackend {
    calls: AtomicUsize,
    last_batch: Mutex<Vec<PendingItem>>,
    translations_by_title: Result<HashMap<String, (String, Option<String>)>, String>,
}

impl TranslateBackend for MockBackend {
    fn translate_batch(&self, items: &[PendingItem]) -> Result<Vec<TranslatedItem>, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.last_batch.lock().unwrap() = items.to_vec();
        match &self.translations_by_title {
            Ok(by_title) => Ok(items
                .iter()
                .filter_map(|item| {
                    by_title
                        .get(&item.title)
                        .map(|(title_zh, summary_zh)| TranslatedItem {
                            key: item.key.clone(),
                            title_zh: title_zh.clone(),
                            summary_zh: summary_zh.clone(),
                        })
                })
                .collect()),
            Err(err) => Err(err.clone()),
        }
    }
}

#[test]
fn content_hash_is_deterministic_and_invalidates_on_change() {
    let a = content_hash("Serve API", Some("HTTP endpoints"));
    let b = content_hash("Serve API", Some("HTTP endpoints"));
    let c = content_hash("Serve API", Some("Updated endpoints"));
    let d = content_hash("Serve API", None);
    assert_eq!(a.len(), 16);
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert_ne!(a, d);
    assert!(
        a.chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
    );
}

#[test]
fn built_in_seed_covers_every_feature_in_repository_registry() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("repo root");
    let reg_raw =
        std::fs::read_to_string(root.join("docs/feature-map/registry.json")).expect("registry");
    let reg: Value = serde_json::from_str(&reg_raw).expect("parse registry");
    let features = reg["features"].as_array().expect("features array");
    let svc = TranslateService::seed_only();

    let mut missing = Vec::new();
    for feat in features {
        let title = feat["title"].as_str().unwrap_or_default();
        let summary = feat["summary"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let key = content_hash(title, summary);
        if svc.get(&key).is_none() {
            missing.push(feat["id"].as_str().unwrap_or_default().to_string());
        }
    }
    assert!(
        missing.is_empty(),
        "seed missing translations for: {missing:?}"
    );
}

#[test]
fn cache_miss_triggers_background_translation_persists_and_reloads_on_restart() {
    let dir = std::env::temp_dir().join(format!(
        "spawn-fm-translate-cache-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let cache_path = dir.join("zh-cache.json");

    let mut translations = HashMap::new();
    translations.insert(
        "Custom Experimental Capability".to_string(),
        (
            "自定义实验能力".to_string(),
            Some("由小模型自动翻译并写入持久缓存。".to_string()),
        ),
    );
    translations.insert(
        "Custom Mission".to_string(),
        ("实验任务九十九".to_string(), None),
    );
    let backend = Arc::new(MockBackend {
        calls: AtomicUsize::new(0),
        last_batch: Mutex::new(Vec::new()),
        translations_by_title: Ok(translations),
    });

    let svc = TranslateService::new(Some(cache_path.clone()), Some(backend.clone()));
    let mut answer = json!({
        "missions": [{
            "id": 99,
            "text": "Custom Mission",
            "features": [{
                "id": "cap-custom-unseen",
                "title": "Custom Experimental Capability",
                "summary": "Translated dynamically by a small model and cached on disk."
            }]
        }]
    });

    // First call is non-blocking: returns null immediately and starts background worker.
    svc.enrich_map_response(&mut answer);
    assert_eq!(
        answer["missions"][0]["features"][0]["title_zh"],
        Value::Null
    );
    assert_eq!(answer["i18n"]["zh_cached"], 0);
    assert_eq!(answer["i18n"]["zh_total"], 1);
    assert_eq!(answer["i18n"]["zh_pending"], 1);
    assert_eq!(answer["i18n"]["translator_configured"], true);

    assert!(svc.wait_until_idle(Duration::from_secs(3)));
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    assert!(
        cache_path.is_file(),
        "disk cache must be written atomically"
    );

    // Second read hits in-memory cache without re-invoking backend.
    let mut second = answer.clone();
    svc.enrich_map_response(&mut second);
    assert_eq!(
        second["missions"][0]["features"][0]["title_zh"],
        "自定义实验能力"
    );
    assert_eq!(
        second["missions"][0]["features"][0]["summary_zh"],
        "由小模型自动翻译并写入持久缓存。"
    );
    assert_eq!(second["i18n"]["zh_cached"], 1);
    assert_eq!(second["i18n"]["zh_pending"], 0);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);

    // Reloading a brand new service from disk hits cache with zero backend calls.
    let zero_backend = Arc::new(MockBackend {
        calls: AtomicUsize::new(0),
        last_batch: Mutex::new(Vec::new()),
        translations_by_title: Err("must not be called on warm cache".to_string()),
    });
    let reloaded = TranslateService::new(Some(cache_path), Some(zero_backend.clone()));
    let mut third = answer;
    reloaded.enrich_map_response(&mut third);
    assert_eq!(
        third["missions"][0]["features"][0]["title_zh"],
        "自定义实验能力"
    );
    assert_eq!(third["missions"][0]["text_zh"], "实验任务九十九");
    assert_eq!(zero_backend.calls.load(Ordering::SeqCst), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failing_backend_fails_open_and_respects_backoff() {
    let backend = Arc::new(MockBackend {
        calls: AtomicUsize::new(0),
        last_batch: Mutex::new(Vec::new()),
        translations_by_title: Err("HTTP 503 Bearer secret-should-never-leak".to_string()),
    });
    let svc = TranslateService::new(None, Some(backend.clone()));
    let mut answer = json!({
        "missions": [{
            "id": 1,
            "text": "Uncached Mission",
            "features": [{
                "id": "cap-fail-open",
                "title": "Failing Translation Test",
                "summary": "Should not break /api/features when small model is down."
            }]
        }]
    });
    svc.enrich_map_response(&mut answer);
    assert!(svc.wait_until_idle(Duration::from_secs(3)));
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        answer["missions"][0]["features"][0]["title_zh"],
        Value::Null
    );

    // Immediate subsequent call must be suppressed by 60s backoff.
    let mut again = answer;
    svc.enrich_map_response(&mut again);
    assert!(svc.wait_until_idle(Duration::from_secs(1)));
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn parses_openai_and_anthropic_responses_with_or_without_fences() {
    let openai_raw = serde_json::to_string(&json!({
        "choices": [{
            "message": {
                "content": "```json\n{\"translations\":[{\"key\":\"abcd1234\",\"title_zh\":\"状态概览\",\"summary_zh\":\"实时汇总能力状态。\"}]}\n```"
            }
        }]
    }))
    .unwrap();
    let parsed_oai = parse_llm_response(FeatureTranslateProtocol::OpenAiChat, &openai_raw).unwrap();
    assert_eq!(parsed_oai.len(), 1);
    assert_eq!(parsed_oai[0].key, "abcd1234");
    assert_eq!(parsed_oai[0].title_zh, "状态概览");
    assert_eq!(
        parsed_oai[0].summary_zh.as_deref(),
        Some("实时汇总能力状态。")
    );

    let anthropic_raw = serde_json::to_string(&json!({
        "content": [{
            "type": "text",
            "text": "{\"translations\":[{\"key\":\"deadbeef\",\"title_zh\":\"依赖检查\",\"summary_zh\":null}]}"
        }]
    }))
    .unwrap();
    let parsed_ant =
        parse_llm_response(FeatureTranslateProtocol::AnthropicMessages, &anthropic_raw).unwrap();
    assert_eq!(parsed_ant.len(), 1);
    assert_eq!(parsed_ant[0].key, "deadbeef");
    assert_eq!(parsed_ant[0].title_zh, "依赖检查");
    assert_eq!(parsed_ant[0].summary_zh, None);
}

fn spawn_mock_anthropic_relay(
    expected_key: String,
    title_zh: &'static str,
    summary_zh: &'static str,
) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("addr");
    let handle = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().expect("accept");
        let mut req_bytes = Vec::new();
        let mut tmp = [0_u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            let n = sock.read(&mut tmp).expect("read req");
            if n == 0 {
                break;
            }
            req_bytes.extend_from_slice(&tmp[..n]);
            if header_end.is_none()
                && let Some(pos) = req_bytes.windows(4).position(|w| w == b"\r\n\r\n")
            {
                header_end = Some(pos + 4);
                let hdrs = String::from_utf8_lossy(&req_bytes[..pos]);
                for line in hdrs.lines() {
                    if let Some((name, val)) = line.split_once(':')
                        && name.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = val.trim().parse::<usize>().unwrap_or(0);
                    }
                }
            }
            if let Some(end) = header_end
                && req_bytes.len() >= end + content_len
            {
                break;
            }
        }
        let body = serde_json::to_string(&json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string(&json!({
                    "translations": [{
                        "key": expected_key,
                        "title_zh": title_zh,
                        "summary_zh": summary_zh
                    }]
                })).unwrap()
            }]
        }))
        .unwrap();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).expect("write response");
        let _ = sock.flush();
    });
    (addr, handle)
}

#[test]
fn loopback_http_backend_translates_against_local_tcp_relay() {
    let key = content_hash("Loopback Relay Capability", Some("Served over local relay"));
    let (addr, server) = spawn_mock_anthropic_relay(
        key.clone(),
        "本地中继翻译",
        "通过本地回环 HTTP 中继完成翻译。",
    );

    let cfg = FeatureTranslateLlmConfig {
        url: format!("http://{addr}/v1/messages"),
        model: "deepseek-chat".to_string(),
        api_key: Some(SecretString::new("local-key")),
        protocol: FeatureTranslateProtocol::AnthropicMessages,
    };
    let req_body = super::super::translate::build_llm_request_body(
        &cfg,
        &[PendingItem {
            key: key.clone(),
            id: Some("cap-loopback".to_string()),
            title: "Loopback Relay Capability".to_string(),
            summary: Some("Served over local relay".to_string()),
        }],
    )
    .expect("build body");
    assert!(req_body.contains("Loopback Relay Capability"));

    // Drive the actual HTTP backend via TranslateService against the local listener.
    let dir = std::env::temp_dir().join(format!(
        "spawn-fm-loopback-http-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let cache_path = dir.join("cache.json");
    let svc = TranslateService::new(
        Some(cache_path),
        Some(Arc::new(HttpTranslateBackend { config: cfg })),
    );
    let mut answer = json!({
        "missions": [{
            "id": 4,
            "text": "Spawn RSI",
            "features": [{
                "id": "cap-loopback",
                "title": "Loopback Relay Capability",
                "summary": "Served over local relay"
            }]
        }]
    });
    svc.enrich_map_response(&mut answer);
    assert!(svc.wait_until_idle(Duration::from_secs(3)));
    server.join().expect("server");
    assert_eq!(
        svc.get(&key).map(|e| e.title_zh),
        Some("本地中继翻译".to_string())
    );
    let _ = std::fs::remove_dir_all(&dir);
}
