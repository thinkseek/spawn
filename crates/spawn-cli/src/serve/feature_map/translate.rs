//! Non-blocking Chinese translation cache for `#/features` (`GET /api/features`).
//!
//! Keeps capability translation strictly in the backend so browser clients remain
//! thin:
//! 1. Built-in seed translations (`docs/feature-map/translations.zh.json`) load at
//!    zero runtime cost so stateless control planes have instant coverage.
//! 2. Persistent disk cache (`feature-map-zh-cache.json`) stores any dynamically
//!    translated entries keyed by content hash (`content_hash(title, summary)`),
//!    automatically invalidating when English text changes.
//! 3. When an uncached capability appears and a small-model endpoint is
//!    configured, a single deduplicated background worker translates up to
//!    [`MAX_BATCH_ITEMS`] entries per pass with fail-open 60s error backoff,
//!    never blocking `/api/features` responses.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::{
    FeatureTranslateLlmConfig, FeatureTranslateProtocol, feature_translate_cache_path,
    feature_translate_llm_config,
};

use super::values::first_line;

const SEED_JSON: &str = include_str!("../../../../../docs/feature-map/translations.zh.json");

const MAX_BATCH_ITEMS: usize = 20;
const RETRY_COOLDOWN_MS: i64 = 60_000;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct TranslationEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) id: Option<String>,
    pub(super) title_zh: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) summary_zh: Option<String>,
    #[serde(default)]
    pub(super) source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheFile {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(default)]
    entries: BTreeMap<String, TranslationEntry>,
}

fn default_schema_version() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PendingItem {
    pub(super) key: String,
    pub(super) id: Option<String>,
    pub(super) title: String,
    pub(super) summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TranslatedItem {
    pub(super) key: String,
    pub(super) title_zh: String,
    pub(super) summary_zh: Option<String>,
}

pub(super) trait TranslateBackend: Send + Sync {
    fn translate_batch(&self, items: &[PendingItem]) -> Result<Vec<TranslatedItem>, String>;
}

struct TranslateInner {
    entries: RwLock<HashMap<String, TranslationEntry>>,
    cache_path: Option<PathBuf>,
    backend: Option<Arc<dyn TranslateBackend>>,
    in_flight: AtomicBool,
    last_error_ms: Mutex<Option<i64>>,
}

/// Thread-safe translation cache + deduplicated background small-model worker.
#[derive(Clone)]
pub(super) struct TranslateService {
    inner: Arc<TranslateInner>,
}

static GLOBAL_SERVICE: OnceLock<TranslateService> = OnceLock::new();

impl TranslateService {
    /// Shared process-wide service initialized cleanly from config and disk cache.
    pub(super) fn global() -> &'static Self {
        GLOBAL_SERVICE.get_or_init(Self::from_env)
    }

    fn from_env() -> Self {
        if cfg!(test) {
            return Self::seed_only();
        }
        let cache_path = feature_translate_cache_path();
        let backend = feature_translate_llm_config()
            .map(|config| Arc::new(HttpTranslateBackend { config }) as Arc<dyn TranslateBackend>);
        Self::new(cache_path, backend)
    }

    /// Pure in-memory seed-only service (zero disk or network I/O).
    pub(super) fn seed_only() -> Self {
        Self::new(None, None)
    }

    /// Construct a service with an explicit cache path and backend (used by tests).
    pub(super) fn new(
        cache_path: Option<PathBuf>,
        backend: Option<Arc<dyn TranslateBackend>>,
    ) -> Self {
        let mut entries = load_seed_entries();
        if let Some(path) = cache_path.as_deref()
            && let Some(disk_entries) = read_disk_cache(path)
        {
            for (key, value) in disk_entries {
                if !value.title_zh.trim().is_empty() {
                    entries.entry(key).or_insert(value);
                }
            }
        }
        Self {
            inner: Arc::new(TranslateInner {
                entries: RwLock::new(entries),
                cache_path,
                backend,
                in_flight: AtomicBool::new(false),
                last_error_ms: Mutex::new(None),
            }),
        }
    }

    /// Look up one cached entry by content hash.
    #[cfg(test)]
    pub(super) fn get(&self, key: &str) -> Option<TranslationEntry> {
        self.inner
            .entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    /// Enrich `/api/features` JSON non-blockingly with `title_zh`, `summary_zh`,
    /// `text_zh`, and `i18n` coverage metadata. Any uncached entries are queued on
    /// a background thread without blocking this response.
    pub(super) fn enrich_map_response(&self, answer: &mut Value) {
        let mut pending: Vec<PendingItem> = Vec::new();
        let mut seen_pending: HashSet<String> = HashSet::new();
        let mut stats = EnrichStats::default();

        let snapshot: HashMap<String, TranslationEntry> = self
            .inner
            .entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        let Some(missions) = answer.get_mut("missions").and_then(Value::as_array_mut) else {
            return;
        };

        for mission in missions {
            if let Some(mission_obj) = mission.as_object_mut() {
                enrich_mission(
                    mission_obj,
                    &snapshot,
                    &mut pending,
                    &mut seen_pending,
                    &mut stats,
                );
            }
        }

        if !pending.is_empty() {
            self.maybe_spawn_batch(pending);
        }

        if let Some(root) = answer.as_object_mut() {
            root.insert(
                "i18n".to_string(),
                json!({
                    "zh_cached": stats.zh_cached,
                    "zh_total": stats.zh_total,
                    "zh_pending": stats.pending_total,
                    "translator_configured": self.inner.backend.is_some(),
                }),
            );
        }
    }

    /// Enrich and wait up to `timeout` if a background translation job is running
    /// (intended for deterministic unit testing).
    #[cfg(test)]
    pub(super) fn wait_until_idle(&self, timeout: Duration) -> bool {
        let start = std::time::Instant::now();
        while self.inner.in_flight.load(Ordering::Acquire) {
            if start.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    fn maybe_spawn_batch(&self, items: Vec<PendingItem>) {
        let Some(backend) = self.inner.backend.clone() else {
            return;
        };
        let now = now_ms();
        {
            let last_err = self
                .inner
                .last_error_ms
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(prev) = *last_err
                && now.saturating_sub(prev) < RETRY_COOLDOWN_MS
            {
                return;
            }
        }
        if self
            .inner
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let inner = Arc::clone(&self.inner);
        if let Err(err) = std::thread::Builder::new()
            .name("feature-map-translate".to_string())
            .spawn(move || run_translation_job(&inner, &backend, &items))
        {
            eprintln!("feature map translate: spawn worker failed: {err}");
            self.inner.in_flight.store(false, Ordering::Release);
        }
    }
}

#[derive(Default)]
struct EnrichStats {
    zh_cached: usize,
    zh_total: usize,
    pending_total: usize,
}

fn queue_pending(
    pending: &mut Vec<PendingItem>,
    seen: &mut HashSet<String>,
    key: String,
    id: Option<String>,
    title: String,
    summary: Option<String>,
) {
    if seen.insert(key.clone()) && pending.len() < MAX_BATCH_ITEMS {
        pending.push(PendingItem {
            key,
            id,
            title,
            summary,
        });
    }
}

fn enrich_mission(
    mission_obj: &mut serde_json::Map<String, Value>,
    snapshot: &HashMap<String, TranslationEntry>,
    pending: &mut Vec<PendingItem>,
    seen_pending: &mut HashSet<String>,
    stats: &mut EnrichStats,
) {
    let mission_line = mission_obj
        .get("text")
        .and_then(Value::as_str)
        .map(first_line)
        .filter(|text| !text.is_empty());
    let text_zh = mission_line.as_deref().and_then(|title| {
        let key = content_hash(title, None);
        if let Some(entry) = snapshot.get(&key) {
            Some(json!(entry.title_zh))
        } else {
            queue_pending(pending, seen_pending, key, None, title.to_string(), None);
            None
        }
    });
    mission_obj.insert("text_zh".to_string(), text_zh.unwrap_or(Value::Null));

    if let Some(features) = mission_obj
        .get_mut("features")
        .and_then(Value::as_array_mut)
    {
        for feature in features {
            if let Some(obj) = feature.as_object_mut() {
                enrich_feature(obj, snapshot, pending, seen_pending, stats);
            }
        }
    }
}

fn enrich_feature(
    obj: &mut serde_json::Map<String, Value>,
    snapshot: &HashMap<String, TranslationEntry>,
    pending: &mut Vec<PendingItem>,
    seen_pending: &mut HashSet<String>,
    stats: &mut EnrichStats,
) {
    let id = obj.get("id").and_then(Value::as_str).map(str::to_string);
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let summary = obj
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if title.trim().is_empty() {
        obj.insert("title_zh".to_string(), Value::Null);
        obj.insert("summary_zh".to_string(), Value::Null);
        return;
    }
    stats.zh_total += 1;
    let key = content_hash(&title, summary.as_deref());
    if let Some(entry) = snapshot.get(&key) {
        stats.zh_cached += 1;
        obj.insert("title_zh".to_string(), json!(entry.title_zh));
        let summary_val = entry
            .summary_zh
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or(Value::Null, |s| json!(s));
        obj.insert("summary_zh".to_string(), summary_val);
    } else {
        stats.pending_total += 1;
        obj.insert("title_zh".to_string(), Value::Null);
        obj.insert("summary_zh".to_string(), Value::Null);
        queue_pending(pending, seen_pending, key, id, title, summary);
    }
}

fn run_translation_job(
    inner: &Arc<TranslateInner>,
    backend: &Arc<dyn TranslateBackend>,
    items: &[PendingItem],
) {
    struct ResetInFlight<'a>(&'a AtomicBool);
    impl Drop for ResetInFlight<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let _reset = ResetInFlight(&inner.in_flight);

    let meta_by_key: HashMap<String, Option<String>> = items
        .iter()
        .map(|item| (item.key.clone(), item.id.clone()))
        .collect();

    match backend.translate_batch(items) {
        Ok(translated) => {
            let mut updated = false;
            let snapshot: BTreeMap<String, TranslationEntry> = {
                let mut guard = inner
                    .entries
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for item in translated {
                    let Some(id_opt) = meta_by_key.get(&item.key) else {
                        continue;
                    };
                    let title_zh = item.title_zh.trim().to_string();
                    if title_zh.is_empty() {
                        continue;
                    }
                    let summary_zh = item
                        .summary_zh
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    guard.insert(
                        item.key,
                        TranslationEntry {
                            id: id_opt.clone(),
                            title_zh,
                            summary_zh,
                            source: "model".to_string(),
                        },
                    );
                    updated = true;
                }
                guard
                    .iter()
                    .filter(|(_, v)| v.source != "seed")
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            };
            if updated
                && let Some(path) = inner.cache_path.as_deref()
                && let Err(error) = write_disk_cache(path, &snapshot)
            {
                eprintln!(
                    "feature map translate: failed to persist cache at {}: {error}",
                    path.display()
                );
            }
            let mut err_guard = inner
                .last_error_ms
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *err_guard = None;
        }
        Err(error) => {
            let mut err_guard = inner
                .last_error_ms
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *err_guard = Some(now_ms());
            eprintln!(
                "feature map translate: small-model call failed (fail-open): {}",
                scrub_credentials(&error)
            );
        }
    }
}

/// Deterministic 16-hex SHA-256 cache key for `(title, summary)`.
pub(super) fn content_hash(title: &str, summary: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(title.as_bytes());
    hasher.update([0_u8]);
    if let Some(summary) = summary {
        hasher.update(summary.as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn load_seed_entries() -> HashMap<String, TranslationEntry> {
    match serde_json::from_str::<CacheFile>(SEED_JSON) {
        Ok(file) => file.entries.into_iter().collect(),
        Err(error) => {
            eprintln!("feature map translate: invalid built-in seed JSON: {error}");
            HashMap::new()
        }
    }
}

fn read_disk_cache(path: &Path) -> Option<BTreeMap<String, TranslationEntry>> {
    let raw = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            eprintln!(
                "feature map translate: cannot read cache {}: {error}",
                path.display()
            );
            return None;
        }
    };
    match serde_json::from_str::<CacheFile>(&raw) {
        Ok(file) => Some(file.entries),
        Err(error) => {
            eprintln!(
                "feature map translate: ignoring corrupt cache {}: {error}",
                path.display()
            );
            None
        }
    }
}

fn write_disk_cache(
    path: &Path,
    entries: &BTreeMap<String, TranslationEntry>,
) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("mkdir {}: {error}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("feature-map-zh-cache.json");
    let tmp_name = format!(".{file_name}.tmp.{}.{}", std::process::id(), now_nanos());
    let tmp_path = path.with_file_name(tmp_name);
    let payload = serde_json::to_string_pretty(&CacheFile {
        schema_version: 1,
        entries: entries.clone(),
    })
    .map_err(|error| format!("serialize cache: {error}"))?;

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
    }
    let mut handle = opts
        .open(&tmp_path)
        .map_err(|error| format!("create {}: {error}", tmp_path.display()))?;
    if let Err(error) = handle
        .write_all(payload.as_bytes())
        .and_then(|()| handle.write_all(b"\n"))
        .and_then(|()| handle.sync_all())
    {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("write {}: {error}", tmp_path.display()));
    }
    drop(handle);
    if let Err(error) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("rename {}: {error}", path.display()));
    }
    Ok(())
}

pub(super) struct HttpTranslateBackend {
    pub(super) config: FeatureTranslateLlmConfig,
}

impl TranslateBackend for HttpTranslateBackend {
    fn translate_batch(&self, items: &[PendingItem]) -> Result<Vec<TranslatedItem>, String> {
        let body = build_llm_request_body(&self.config, items)?;
        let raw_response = match parse_loopback_http_url(&self.config.url) {
            Some((host_header, addr, path_and_query)) => {
                post_loopback_http(&host_header, addr, &path_and_query, &self.config, &body)?
            }
            None => post_via_curl(&self.config, &body)?,
        };
        parse_llm_response(self.config.protocol, &raw_response)
    }
}

pub(super) fn build_llm_request_body(
    config: &FeatureTranslateLlmConfig,
    items: &[PendingItem],
) -> Result<String, String> {
    let input_items: Vec<Value> = items
        .iter()
        .map(|item| {
            json!({
                "key": item.key,
                "id": item.id,
                "title": item.title,
                "summary": item.summary,
            })
        })
        .collect();
    let system_prompt = "You are a precise software architecture translator. Translate each capability's `title` and `summary` into clear, natural Simplified Chinese suitable for an engineering dashboard. Preserve exact technical identifiers (Git, PostgreSQL, ETag, SSE, systemd, D6, RSI, CLI, MCP, API). Reply with valid JSON ONLY matching {\"translations\":[{\"key\":\"...\",\"title_zh\":\"...\",\"summary_zh\":\"...\"}]}. Do not add markdown fences or prose.";
    let user_prompt = format!(
        "Translate these capabilities into Simplified Chinese:\n{}",
        serde_json::to_string(&input_items).map_err(|e| format!("encode prompt: {e}"))?
    );
    let payload = match config.protocol {
        FeatureTranslateProtocol::OpenAiChat => json!({
            "model": config.model,
            "temperature": 0.1,
            "messages": [
                {"role": "system", "content": system_prompt},
                {"role": "user", "content": user_prompt}
            ]
        }),
        FeatureTranslateProtocol::AnthropicMessages => json!({
            "model": config.model,
            "max_tokens": 2048,
            "temperature": 0.1,
            "system": system_prompt,
            "messages": [
                {"role": "user", "content": user_prompt}
            ]
        }),
    };
    serde_json::to_string(&payload).map_err(|e| format!("encode LLM body: {e}"))
}

pub(super) fn parse_llm_response(
    protocol: FeatureTranslateProtocol,
    raw_json: &str,
) -> Result<Vec<TranslatedItem>, String> {
    let envelope: Value =
        serde_json::from_str(raw_json).map_err(|e| format!("parse LLM response envelope: {e}"))?;
    let content = match protocol {
        FeatureTranslateProtocol::OpenAiChat => envelope["choices"][0]["message"]["content"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| "OpenAI response missing choices[0].message.content".to_string())?,
        FeatureTranslateProtocol::AnthropicMessages => {
            let blocks = envelope["content"]
                .as_array()
                .ok_or_else(|| "Anthropic response missing content array".to_string())?;
            let text: String = blocks
                .iter()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("");
            if text.is_empty() {
                return Err("Anthropic response contained no text blocks".to_string());
            }
            text
        }
    };

    let cleaned = strip_markdown_fences(&content);
    let parsed: Value = serde_json::from_str(cleaned)
        .or_else(|_| {
            extract_json_object(cleaned)
                .ok_or_else(|| serde_json::Error::io(std::io::Error::other("no JSON object")))
                .and_then(serde_json::from_str)
        })
        .map_err(|e| format!("parse translation JSON content: {e}"))?;

    let rows = parsed["translations"]
        .as_array()
        .ok_or_else(|| "translation JSON missing `translations` array".to_string())?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(key) = row["key"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(title_zh) = row["title_zh"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let summary_zh = row["summary_zh"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        out.push(TranslatedItem {
            key: key.to_string(),
            title_zh: title_zh.to_string(),
            summary_zh,
        });
    }
    Ok(out)
}

fn strip_markdown_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix("```") {
        let after_lang = after_open
            .find('\n')
            .map_or(after_open, |idx| &after_open[idx + 1..]);
        if let Some(before_close) = after_lang.strip_suffix("```") {
            return before_close.trim();
        }
    }
    trimmed
}

fn extract_json_object(raw: &str) -> Option<&str> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    (end > start).then_some(&raw[start..=end])
}

fn parse_loopback_http_url(url: &str) -> Option<(String, SocketAddr, String)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let (host, port) = if let Some(after_bracket) = host_port.strip_prefix('[') {
        let (h, p_part) = after_bracket.split_once(']')?;
        let port = p_part
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(80);
        (h, port)
    } else if let Some((h, p_str)) = host_port.rsplit_once(':') {
        let port = p_str.parse::<u16>().ok()?;
        (h, port)
    } else {
        (host_port, 80)
    };
    if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return None;
    }
    let addr = (host, port).to_socket_addrs().ok()?.next()?;
    Some((host_port.to_string(), addr, path_and_query.to_string()))
}

fn post_loopback_http(
    host_header: &str,
    addr: SocketAddr,
    path_and_query: &str,
    config: &FeatureTranslateLlmConfig,
    body: &str,
) -> Result<String, String> {
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| format!("connect {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(HTTP_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HTTP_TIMEOUT));

    let mut req = format!(
        "POST {path_and_query} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Content-Type: application/json\r\n\
         Accept: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n",
        body.len()
    );
    if let Some(secret) = config.api_key.as_ref() {
        match config.protocol {
            FeatureTranslateProtocol::OpenAiChat => {
                let _ = write!(req, "Authorization: Bearer {}\r\n", secret.expose_secret());
            }
            FeatureTranslateProtocol::AnthropicMessages => {
                let _ = write!(req, "x-api-key: {}\r\n", secret.expose_secret());
            }
        }
    }
    if config.protocol == FeatureTranslateProtocol::AnthropicMessages {
        req.push_str("anthropic-version: 2023-06-01\r\n");
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.write_all(body.as_bytes()))
        .and_then(|()| stream.flush())
        .map_err(|e| format!("write loopback HTTP request: {e}"))?;
    let _ = stream.shutdown(std::net::Shutdown::Write);

    let mut raw = Vec::new();
    let mut limited = stream.take(MAX_RESPONSE_BYTES as u64 + 1);
    limited
        .read_to_end(&mut raw)
        .map_err(|e| format!("read loopback HTTP response: {e}"))?;
    if raw.len() > MAX_RESPONSE_BYTES {
        return Err(format!("HTTP response exceeded {MAX_RESPONSE_BYTES} bytes"));
    }
    parse_raw_http_response(&raw)
}

fn parse_raw_http_response(raw: &[u8]) -> Result<String, String> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response (missing header terminator)".to_string())?;
    let headers = String::from_utf8_lossy(&raw[..header_end]);
    let body_bytes = &raw[header_end + 4..];

    let mut lines = headers.lines();
    let status_line = lines.next().unwrap_or_default();
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed HTTP status line: {status_line}"))?;

    let is_chunked = lines.any(|line| {
        if let Some((name, val)) = line.split_once(':') {
            name.trim().eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
        } else {
            false
        }
    });

    let decoded = if is_chunked {
        decode_chunked_body(body_bytes)?
    } else {
        body_bytes.to_vec()
    };
    let text = String::from_utf8(decoded).map_err(|e| format!("non-UTF8 HTTP body: {e}"))?;
    if !(200..300).contains(&status_code) {
        return Err(format!("HTTP {status_code}"));
    }
    Ok(text)
}

fn decode_chunked_body(mut rest: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let Some(pos) = rest.windows(2).position(|w| w == b"\r\n") else {
            return Err("truncated chunked HTTP size".to_string());
        };
        let size_line = std::str::from_utf8(&rest[..pos]).map_err(|_| "invalid chunk header")?;
        let hex_part = size_line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(hex_part, 16)
            .map_err(|_| format!("invalid chunk size {hex_part:?}"))?;
        rest = &rest[pos + 2..];
        if size == 0 {
            break;
        }
        if rest.len() < size + 2 {
            return Err("truncated chunked HTTP body".to_string());
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
    Ok(out)
}

fn post_via_curl(config: &FeatureTranslateLlmConfig, body: &str) -> Result<String, String> {
    struct TempConfigGuard(PathBuf);
    impl Drop for TempConfigGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    let cfg_path = std::env::temp_dir().join(format!(
        "spawn-fm-translate-{}-{}.curl",
        std::process::id(),
        now_nanos()
    ));
    let mut cfg_contents = String::from(
        "header = \"Content-Type: application/json\"\nheader = \"Accept: application/json\"\n",
    );
    if let Some(secret) = config.api_key.as_ref() {
        let escaped = secret
            .expose_secret()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        match config.protocol {
            FeatureTranslateProtocol::OpenAiChat => {
                let _ = writeln!(cfg_contents, "header = \"Authorization: Bearer {escaped}\"");
            }
            FeatureTranslateProtocol::AnthropicMessages => {
                let _ = writeln!(cfg_contents, "header = \"x-api-key: {escaped}\"");
            }
        }
    }
    if config.protocol == FeatureTranslateProtocol::AnthropicMessages {
        cfg_contents.push_str("header = \"anthropic-version: 2023-06-01\"\n");
    }

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&cfg_path)
        .map_err(|e| format!("create curl header config: {e}"))?;
    let _guard = TempConfigGuard(cfg_path.clone());
    file.write_all(cfg_contents.as_bytes())
        .map_err(|e| format!("write curl header config: {e}"))?;
    drop(file);

    let mut child = Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--max-time",
            "25",
            "--fail-with-body",
            "-X",
            "POST",
            "--config",
        ])
        .arg(&cfg_path)
        .args(["--data-binary", "@-", &config.url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn curl: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(body.as_bytes())
            .map_err(|e| format!("write request body to curl: {e}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("wait for curl: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("curl exited {}: {}", output.status, stderr.trim()));
    }
    String::from_utf8(output.stdout).map_err(|e| format!("non-UTF8 curl response: {e}"))
}

fn scrub_credentials(text: &str) -> String {
    let mut scrubbed = crate::alerts::scrub(text);
    for marker in ["key=", "token=", "Bearer "] {
        let mut out = String::with_capacity(scrubbed.len());
        let mut rest = scrubbed.as_str();
        while let Some(at) = rest.find(marker) {
            let start = at + marker.len();
            out.push_str(&rest[..start]);
            let value = &rest[start..];
            let end = value
                .find(|c: char| c.is_whitespace() || matches!(c, '&' | '"' | '\'' | ',' | ')'))
                .unwrap_or(value.len());
            if end > 0 {
                out.push_str("***");
            }
            rest = &value[end..];
        }
        out.push_str(rest);
        scrubbed = out;
    }
    scrubbed.chars().take(300).collect()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}
