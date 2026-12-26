//! Non-blocking Chinese translation cache + background small-model worker for `/api/features`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
#[cfg(test)]
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::{
    FeatureTranslateLlmConfig, FeatureTranslateProtocol, feature_translate_cache_path,
    feature_translate_llm_config,
};
use crate::serve::lock::lock;
use crate::serve::small_model::{llm_text, post_via_curl, redact_credentials};
use crate::serve::{now_ms, trimmed};

use super::answer::first_line;

const SEED_JSON: &str = include_str!("../../../../../docs/feature-map/translations.zh.json");
const MAX_BATCH_ITEMS: usize = 20;
const RETRY_COOLDOWN_MS: i64 = 60_000;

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

#[derive(Clone)]
pub(super) struct TranslateService {
    inner: Arc<TranslateInner>,
}

static GLOBAL_SERVICE: OnceLock<TranslateService> = OnceLock::new();

fn trim_opt(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|v| !v.is_empty())
}

fn opt_trimmed(val: Option<&Value>) -> Option<String> {
    val.and_then(trimmed).map(str::to_string)
}

impl TranslateService {
    pub(super) fn global() -> &'static Self {
        GLOBAL_SERVICE.get_or_init(Self::from_env)
    }

    fn from_env() -> Self {
        if cfg!(test) {
            return Self::seed_only();
        }
        let backend = feature_translate_llm_config()
            .map(|config| Arc::new(HttpTranslateBackend { config }) as Arc<dyn TranslateBackend>);
        Self::new(feature_translate_cache_path(), backend)
    }

    pub(super) fn seed_only() -> Self {
        Self::new(None, None)
    }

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

    #[cfg(test)]
    pub(super) fn get(&self, key: &str) -> Option<TranslationEntry> {
        self.inner
            .entries
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .cloned()
    }

    pub(super) fn enrich_map_response(&self, answer: &mut Value) {
        let Some(missions) = answer.get_mut("missions").and_then(Value::as_array_mut) else {
            return;
        };
        let (pending, zh_cached, zh_total, pending_total) = {
            let entries = self
                .inner
                .entries
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            let mut ctx = EnrichCtx {
                snapshot: &entries,
                pending: Vec::new(),
                seen_pending: HashSet::new(),
                zh_cached: 0,
                zh_total: 0,
                pending_total: 0,
            };
            for mission in missions {
                if let Some(mission_obj) = mission.as_object_mut() {
                    ctx.enrich_mission(mission_obj);
                }
            }
            (ctx.pending, ctx.zh_cached, ctx.zh_total, ctx.pending_total)
        };
        if !pending.is_empty() {
            self.maybe_spawn_batch(pending);
        }
        if let Some(root) = answer.as_object_mut() {
            root.insert(
                "i18n".to_string(),
                json!({"zh_cached": zh_cached, "zh_total": zh_total, "zh_pending": pending_total, "translator_configured": self.inner.backend.is_some()}),
            );
        }
    }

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
        if let Some(prev) = *lock(&self.inner.last_error_ms)
            && now_ms().saturating_sub(prev) < RETRY_COOLDOWN_MS
        {
            return;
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

struct EnrichCtx<'a> {
    snapshot: &'a HashMap<String, TranslationEntry>,
    pending: Vec<PendingItem>,
    seen_pending: HashSet<String>,
    zh_cached: usize,
    zh_total: usize,
    pending_total: usize,
}

impl EnrichCtx<'_> {
    fn queue_pending(&mut self, item: PendingItem) {
        if self.seen_pending.insert(item.key.clone()) && self.pending.len() < MAX_BATCH_ITEMS {
            self.pending.push(item);
        }
    }

    fn enrich_mission(&mut self, mission_obj: &mut serde_json::Map<String, Value>) {
        let text_zh = mission_obj
            .get("text")
            .and_then(Value::as_str)
            .map(first_line)
            .filter(|text| !text.is_empty())
            .and_then(|title| {
                let key = content_hash(&title, None);
                if let Some(entry) = self.snapshot.get(&key) {
                    Some(json!(entry.title_zh))
                } else {
                    self.queue_pending(PendingItem {
                        key,
                        id: None,
                        title,
                        summary: None,
                    });
                    None
                }
            });
        mission_obj.insert("text_zh".to_string(), text_zh.unwrap_or(Value::Null));
        for feature in mission_obj
            .get_mut("features")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if let Some(obj) = feature.as_object_mut() {
                self.enrich_feature(obj);
            }
        }
    }

    fn enrich_feature(&mut self, obj: &mut serde_json::Map<String, Value>) {
        let id = obj.get("id").and_then(Value::as_str).map(str::to_string);
        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let summary = opt_trimmed(obj.get("summary"));
        if title.trim().is_empty() {
            obj.insert("title_zh".to_string(), Value::Null);
            obj.insert("summary_zh".to_string(), Value::Null);
            return;
        }
        self.zh_total += 1;
        let key = content_hash(&title, summary.as_deref());
        if let Some(entry) = self.snapshot.get(&key) {
            self.zh_cached += 1;
            obj.insert("title_zh".to_string(), json!(entry.title_zh));
            let summary_val =
                trim_opt(entry.summary_zh.as_deref()).map_or(Value::Null, |s| json!(s));
            obj.insert("summary_zh".to_string(), summary_val);
        } else {
            self.pending_total += 1;
            obj.insert("title_zh".to_string(), Value::Null);
            obj.insert("summary_zh".to_string(), Value::Null);
            self.queue_pending(PendingItem {
                key,
                id,
                title,
                summary,
            });
        }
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
    let meta_by_key: HashMap<&str, &Option<String>> =
        items.iter().map(|i| (i.key.as_str(), &i.id)).collect();
    match backend.translate_batch(items) {
        Ok(translated) => {
            let mut updated = false;
            let snapshot: BTreeMap<String, TranslationEntry> = {
                let mut guard = inner
                    .entries
                    .write()
                    .unwrap_or_else(PoisonError::into_inner);
                for item in translated {
                    let Some(&id_opt) = meta_by_key.get(item.key.as_str()) else {
                        continue;
                    };
                    let title_zh = item.title_zh.trim().to_string();
                    if title_zh.is_empty() {
                        continue;
                    }
                    let summary_zh = trim_opt(item.summary_zh.as_deref()).map(str::to_string);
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
            *lock(&inner.last_error_ms) = None;
        }
        Err(error) => {
            *lock(&inner.last_error_ms) = Some(now_ms());
            eprintln!(
                "feature map translate: small-model call failed (fail-open): {}",
                scrub_credentials(&error)
            );
        }
    }
}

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
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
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
    let tmp_path = path.with_file_name(format!(
        ".{file_name}.tmp.{}.{}.{}",
        std::process::id(),
        now_ms(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    let payload = serde_json::to_string_pretty(&CacheFile {
        schema_version: 1,
        entries: entries.clone(),
    })
    .map_err(|error| format!("serialize cache: {error}"))?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(0o600);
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
        parse_llm_response(self.config.protocol, &post_via_curl(&self.config, &body)?)
    }
}

pub(super) fn build_llm_request_body(
    config: &FeatureTranslateLlmConfig,
    items: &[PendingItem],
) -> Result<String, String> {
    let input_items: Vec<Value> = items
        .iter()
        .map(|i| json!({"key": i.key, "id": i.id, "title": i.title, "summary": i.summary}))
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
    let content = llm_text(protocol, raw_json)?;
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
        let (Some(key), Some(title_zh)) = (
            opt_trimmed(row.get("key")),
            opt_trimmed(row.get("title_zh")),
        ) else {
            continue;
        };
        out.push(TranslatedItem {
            key,
            title_zh,
            summary_zh: opt_trimmed(row.get("summary_zh")),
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

fn scrub_credentials(text: &str) -> String {
    redact_credentials(text).chars().take(300).collect()
}
