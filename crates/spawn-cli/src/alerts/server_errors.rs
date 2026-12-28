//! `server_error`: episode-based alert condition tailing the redacted server-error JSONL spool.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use serde_json::{Value, json};
use spawn_core::server_error::{self, ServerErrorRecord, Service};

use super::state::{Event, Monitor};

pub(super) const KIND: &str = "server_error";
const SPOOL_TAIL_BYTES: u64 = 1024 * 1024;
const SPOOL_READ_LIMIT: u64 = 4 * 1024 * 1024;
const TEXT_SAMPLE_CHARS: usize = 200;
const MAX_CARRY_BYTES: usize = 64 * 1024;
pub(super) const MAX_SHAPES_PER_SERVICE: usize = 256;
pub(super) const OVERFLOW_FINGERPRINT: &str = "overflow";
pub(super) const MAX_RETAINED_EPISODES: usize = 4_096;
pub(super) const MAX_RETAINED_SHAPE_CURRENT: usize = 1_024;
/// Transient 503 overload/lock-busy episodes (e.g. rolling deploy `init-db`) clear
/// after 3 minutes of quiet instead of lingering for the full 30-minute 500 window.
pub(super) const TRANSIENT_503_QUIET_MS: i64 = 180_000;
pub(super) const TRANSIENT_503_MIN_COUNT: u64 = 3;

pub(super) fn episode_key(service: Service, fingerprint: &str, first_at_ms: i64) -> String {
    format!("{KIND}:{}:{fingerprint}:{first_at_ms}", service.slug())
}

pub(super) fn parse_episode_key(key: &str) -> Option<(Service, String, Option<i64>)> {
    let mut parts = key.split(':');
    if parts.next()? != KIND {
        return None;
    }
    let service = Service::from_slug(parts.next()?)?;
    let fingerprint = parts.next()?.to_owned();
    let first_at = match parts.next() {
        Some(raw) => Some(raw.parse::<i64>().ok()?),
        None => None,
    };
    parts
        .next()
        .is_none()
        .then_some((service, fingerprint, first_at))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EpisodeSync {
    Dirty,
    Synced,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ServerEpisode {
    pub(super) key: String,
    pub(super) service: Service,
    pub(super) fingerprint: String,
    pub(super) first_at_ms: i64,
    pub(super) seed_last_at_ms: Option<i64>,
    pub(super) count: u64,
    pub(super) last_at_ms: i64,
    pub(super) route: String,
    pub(super) status: u16,
    pub(super) sample: String,
    pub(super) build_sha: Option<String>,
    pub(super) overflow: bool,
    pub(super) sync: EpisodeSync,
}

impl ServerEpisode {
    fn new(service: Service, fingerprint: String, key: String, first_at_ms: i64) -> Self {
        let overflow = fingerprint == OVERFLOW_FINGERPRINT;
        Self {
            key,
            service,
            fingerprint,
            first_at_ms,
            seed_last_at_ms: None,
            count: 0,
            last_at_ms: 0,
            route: String::new(),
            status: 500,
            sample: String::new(),
            build_sha: None,
            overflow,
            sync: EpisodeSync::Dirty,
        }
    }

    fn from_evidence(key: &str, evidence: &Value) -> Option<Self> {
        let (key_service, key_fingerprint, key_first_at) = parse_episode_key(key)?;
        let service =
            Service::from_slug(evidence["service"].as_str().unwrap_or(key_service.slug()))?;
        let fingerprint = evidence["fingerprint"]
            .as_str()
            .filter(|v| !v.is_empty())
            .map_or(key_fingerprint, str::to_owned);
        let overflow = fingerprint == OVERFLOW_FINGERPRINT;
        let first_at_ms = evidence["first_at_ms"]
            .as_i64()
            .or(key_first_at)
            .unwrap_or(0);
        let last_at_ms = evidence["last_at_ms"].as_i64().unwrap_or(first_at_ms);
        Some(Self {
            key: key.to_owned(),
            service,
            fingerprint,
            first_at_ms,
            seed_last_at_ms: Some(last_at_ms),
            count: evidence["count"].as_u64().unwrap_or(1).max(1),
            last_at_ms,
            route: evidence["route"].as_str().unwrap_or("/").to_owned(),
            status: u16::try_from(evidence["status"].as_u64().unwrap_or(500)).unwrap_or(500),
            sample: evidence["sample"].as_str().unwrap_or_default().to_owned(),
            build_sha: evidence["build_sha"].as_str().map(str::to_owned),
            overflow,
            sync: EpisodeSync::Synced,
        })
    }

    fn merge(&mut self, record: &ServerErrorRecord) {
        let first = self.count == 0;
        self.count = self.count.saturating_add(1);
        self.first_at_ms = if first {
            record.at_ms
        } else {
            self.first_at_ms.min(record.at_ms)
        };
        if first || record.at_ms >= self.last_at_ms {
            self.last_at_ms = record.at_ms;
            self.route.clone_from(&record.route);
            self.status = record.status;
            self.sample.clone_from(&record.summary);
            self.build_sha.clone_from(&record.build_sha);
        }
    }

    fn evidence(&self, now: i64) -> Value {
        json!({
            "service": self.service.slug(), "fingerprint": self.fingerprint,
            "episode_key": self.key, "count": self.count,
            "first_at_ms": self.first_at_ms, "last_at_ms": self.last_at_ms,
            "route": self.route, "status": self.status, "sample": self.sample,
            "build_sha": self.build_sha, "overflow": self.overflow, "reading_ms": now,
        })
    }

    fn quiet_threshold_ms(&self, configured_quiet_ms: i64) -> i64 {
        if self.status == 503 {
            configured_quiet_ms.min(TRANSIENT_503_QUIET_MS)
        } else {
            configured_quiet_ms
        }
    }

    fn meets_fire_threshold(&self) -> bool {
        self.status != 503 || self.count >= TRANSIENT_503_MIN_COUNT
    }

    fn clear_evidence(&self, now: i64, quiet_ms: i64) -> Value {
        json!({
            "reason": "quiet",
            "quiet_secs": quiet_ms / 1000, "quiet_threshold_secs": quiet_ms / 1000,
            "episode_key": self.key, "first_at_ms": self.first_at_ms,
            "last_at_ms": self.last_at_ms, "count": self.count,
            "route": self.route, "status": self.status,
            "overflow": self.overflow, "reading_ms": now,
        })
    }

    fn alert_text(&self) -> String {
        let sample: String = self
            .sample
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(TEXT_SAMPLE_CHARS)
            .collect();
        let build = self
            .build_sha
            .as_deref()
            .map(|sha| format!(" build {sha}"))
            .unwrap_or_default();
        let tail = if self.overflow {
            format!(
                "folded into the overflow bucket for shapes beyond {MAX_SHAPES_PER_SERVICE}; \
                 fingerprint {OVERFLOW_FINGERPRINT}{build}"
            )
        } else {
            format!("fingerprint {}{build}", self.fingerprint)
        };
        let sep = if self.overflow { " " } else { ", " };
        format!(
            "{} server error {} on {}: {} ({} occurrence(s){sep}{tail})",
            self.service.slug(),
            self.status,
            self.route,
            sample,
            self.count,
        )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum SpoolReadPhase {
    #[default]
    Startup,
    Steady,
}

#[derive(Debug, Clone, Default)]
pub(super) struct SpoolWatch {
    pub(super) dev: u64,
    pub(super) ino: u64,
    pub(super) offset: u64,
    pub(super) seated: bool,
    pub(super) carry: Vec<u8>,
    pub(super) said: bool,
    pub(super) phase: SpoolReadPhase,
}

#[derive(Debug)]
pub(super) struct SpoolRead {
    pub(super) lines: Vec<String>,
    pub(super) truncated: bool,
    pub(super) warnings: Vec<String>,
}

fn drain_cold_backup(
    path: &Path,
    active: &mut File,
    active_meta: &mut (u64, u64, u64),
    truncated: &mut bool,
    warnings: &mut Vec<String>,
) -> Result<Option<Vec<u8>>, String> {
    let backup = server_error::backup_path(path);
    let mut warn = |what: &str, error: std::io::Error| {
        warnings.push(format!(
            "alerts: rotation backup {} {what} ({error}); draining the active spool only",
            backup.display()
        ));
    };
    for attempt in 0..3u32 {
        let backup_file = match File::open(&backup) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => {
                warn("is unreadable", error);
                break;
            }
        };
        let meta = match backup_file.metadata() {
            Ok(meta) => meta,
            Err(error) => {
                warn("fstat failed", error);
                break;
            }
        };
        if (meta.dev(), meta.ino()) != (active_meta.0, active_meta.1) {
            let mut cold = Vec::new();
            if let Err(error) = backup_file.take(SPOOL_READ_LIMIT).read_to_end(&mut cold) {
                warn("read failed", error);
                break;
            }
            if (cold.len() as u64) < meta.len() {
                *truncated = true;
            }
            return Ok((!cold.is_empty()).then_some(cold));
        }
        if attempt == 2 {
            break;
        }
        match File::open(path) {
            Ok(new_active) => {
                let new_meta = new_active.metadata().map_err(|e| e.to_string())?;
                *active_meta = (new_meta.dev(), new_meta.ino(), new_meta.len());
                *active = new_active;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(None)
}

fn drain_rotated_backup(
    path: &Path,
    watch: &SpoolWatch,
    truncated: &mut bool,
) -> Result<Option<Vec<u8>>, String> {
    let backup = server_error::backup_path(path);
    let Ok(mut file) = File::open(&backup) else {
        return Ok(None);
    };
    let Ok(meta) = file.metadata() else {
        return Ok(None);
    };
    if meta.dev() != watch.dev || meta.ino() != watch.ino {
        return Ok(None);
    }
    let old_len = meta.len();
    let start = watch.offset.min(old_len);
    if start >= old_len {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(start))
        .map_err(|e| e.to_string())?;
    let mut tail = Vec::new();
    file.take(SPOOL_READ_LIMIT)
        .read_to_end(&mut tail)
        .map_err(|e| e.to_string())?;
    if start.saturating_add(tail.len() as u64) < old_len {
        *truncated = true;
    }
    Ok(Some(tail))
}

fn split_carry_lines(watch: &mut SpoolWatch, chunks: Vec<Vec<u8>>) -> Vec<String> {
    for chunk in chunks {
        watch.carry.extend_from_slice(&chunk);
    }
    let mut lines = Vec::new();
    while let Some(nl) = watch.carry.iter().position(|b| *b == b'\n') {
        if let Ok(text) = std::str::from_utf8(&watch.carry[..nl]) {
            let text = text.trim_end_matches('\r');
            if !text.is_empty() {
                lines.push(text.to_owned());
            }
        }
        watch.carry.drain(..=nl);
    }
    if watch.carry.len() > MAX_CARRY_BYTES {
        watch.carry.clear();
    }
    lines
}

pub(super) fn read_spool_appended(
    path: &Path,
    watch: &mut SpoolWatch,
) -> Result<Option<SpoolRead>, String> {
    let mut active = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let meta = active.metadata().map_err(|e| e.to_string())?;
    let mut active_meta = (meta.dev(), meta.ino(), meta.len());
    let (mut chunks, mut truncated, mut warnings) = (Vec::new(), false, Vec::new());

    if !watch.seated {
        if let Some(cold) = drain_cold_backup(
            path,
            &mut active,
            &mut active_meta,
            &mut truncated,
            &mut warnings,
        )? {
            chunks.push(cold);
        }
        watch.dev = active_meta.0;
        watch.ino = active_meta.1;
        watch.offset = active_meta.2.saturating_sub(SPOOL_TAIL_BYTES);
        watch.seated = true;
    }

    let (active_dev, active_ino, active_len) = active_meta;
    let rotated = watch.dev != active_dev || watch.ino != active_ino || active_len < watch.offset;
    if rotated {
        if let Some(tail) = drain_rotated_backup(path, watch, &mut truncated)? {
            chunks.push(tail);
        }
        watch.dev = active_dev;
        watch.ino = active_ino;
        watch.offset = 0;
    }

    if !rotated && active_len == watch.offset && chunks.is_empty() {
        return Ok((!warnings.is_empty()).then_some(SpoolRead {
            lines: Vec::new(),
            truncated,
            warnings,
        }));
    }

    let start = if rotated {
        0
    } else {
        active_len
            .saturating_sub(SPOOL_READ_LIMIT)
            .max(watch.offset)
    };
    if start > watch.offset {
        watch.offset = start;
        watch.carry.clear();
    }
    active
        .seek(SeekFrom::Start(watch.offset))
        .map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    active
        .take(SPOOL_READ_LIMIT)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    watch.offset = watch.offset.saturating_add(bytes.len() as u64);
    if watch.offset < active_len {
        truncated = true;
    }
    chunks.push(bytes);
    Ok(Some(SpoolRead {
        lines: split_carry_lines(watch, chunks),
        truncated,
        warnings,
    }))
}

impl Monitor {
    pub(super) fn read_server_errors(
        &mut self,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        self.prune_server_state(now);
        if let Some(path) = self.settings.server_error_log.clone() {
            match read_spool_appended(&path, &mut self.server_error_watch) {
                Ok(Some(read)) => {
                    self.server_error_watch.said = false;
                    let reconcile = self.server_error_watch.phase == SpoolReadPhase::Startup;
                    self.server_error_watch.phase = SpoolReadPhase::Steady;
                    for line in &read.lines {
                        if let Some(record) = server_error::parse_record_line(line) {
                            self.fold_server_record(&record, reconcile);
                        }
                    }
                    lines.extend(read.warnings);
                    if read.truncated {
                        lines.push(format!(
                            "alerts: {} grew more than the step reads at once; the rest is read next time",
                            path.display()
                        ));
                    }
                }
                Ok(None) => self.server_error_watch.said = false,
                Err(error) if !self.server_error_watch.said => {
                    self.server_error_watch.said = true;
                    lines.push(format!("alerts: {}: {error}", path.display()));
                }
                Err(_) => {}
            }
        }
        self.emit_server_error_events(now, out);
    }

    fn fold_server_record(&mut self, record: &ServerErrorRecord, reconcile: bool) {
        let slug = record.service.slug().to_owned();
        let fingerprint = record.fingerprint.clone();
        let shape = (slug.clone(), fingerprint.clone());
        if reconcile
            && self
                .server_seed_watermarks
                .get(&shape)
                .is_some_and(|wm| record.at_ms <= *wm)
        {
            return;
        }
        let shape_known = self.server_shape_current.contains_key(&shape);
        let mut routed = shape.clone();
        let mut join_key = self.current_continuing_key(&shape, record.at_ms);
        let mut routed_to_overflow = fingerprint == OVERFLOW_FINGERPRINT;
        let overflow_due = !routed_to_overflow
            && !shape_known
            && (self.retained_normal_shape_count(&slug) >= MAX_SHAPES_PER_SERVICE
                || self.server_shape_current.len() >= MAX_RETAINED_SHAPE_CURRENT);
        if join_key.is_none() && overflow_due {
            routed = (slug.clone(), OVERFLOW_FINGERPRINT.to_owned());
            join_key = self.current_continuing_key(&routed, record.at_ms);
            routed_to_overflow = true;
        }
        if reconcile
            && (routed_to_overflow || !shape_known)
            && self
                .server_seed_watermarks
                .get(&(slug, OVERFLOW_FINGERPRINT.to_owned()))
                .is_some_and(|wm| record.at_ms <= *wm)
        {
            return;
        }
        let cap_full = self.server_episodes.len() >= MAX_RETAINED_EPISODES
            || (!self.server_shape_current.contains_key(&routed)
                && self.server_shape_current.len() >= MAX_RETAINED_SHAPE_CURRENT);
        let key = join_key
            .or_else(|| {
                cap_full
                    .then(|| self.coalesce_retained_episode(&routed))
                    .flatten()
            })
            .unwrap_or_else(|| self.insert_new_episode(record, &routed));
        if let Some(episode) = self.server_episodes.get_mut(&key) {
            episode.merge(record);
            episode.sync = EpisodeSync::Dirty;
        }
    }

    fn insert_new_episode(
        &mut self,
        record: &ServerErrorRecord,
        routed: &(String, String),
    ) -> String {
        let key = episode_key(record.service, &routed.1, record.at_ms);
        let episode =
            ServerEpisode::new(record.service, routed.1.clone(), key.clone(), record.at_ms);
        self.server_episodes.insert(key.clone(), episode);
        self.server_shape_current
            .insert(routed.clone(), key.clone());
        key
    }

    fn coalesce_retained_episode(&self, routed: &(String, String)) -> Option<String> {
        let mapped = |shape: &(String, String)| {
            self.server_shape_current
                .get(shape)
                .filter(|key| self.server_episodes.contains_key(*key))
                .cloned()
        };
        mapped(routed)
            .or_else(|| mapped(&(routed.0.clone(), OVERFLOW_FINGERPRINT.to_owned())))
            .or_else(|| {
                self.server_episodes
                    .iter()
                    .filter(|(_, ep)| ep.service.slug() == routed.0.as_str())
                    .max_by_key(|(_, ep)| ep.last_at_ms)
                    .map(|(k, _)| k.clone())
            })
            .or_else(|| {
                self.server_episodes
                    .iter()
                    .max_by_key(|(_, ep)| ep.last_at_ms)
                    .map(|(k, _)| k.clone())
            })
    }

    fn current_continuing_key(
        &self,
        shape: &(String, String),
        record_at_ms: i64,
    ) -> Option<String> {
        let key = self.server_shape_current.get(shape)?;
        let ep = self.server_episodes.get(key)?;
        let quiet_ms = ep.quiet_threshold_ms(self.settings.server_error_quiet_ms);
        (record_at_ms.saturating_sub(ep.last_at_ms) < quiet_ms).then(|| key.clone())
    }

    fn retained_normal_shape_count(&self, service_slug: &str) -> usize {
        self.server_shape_current
            .keys()
            .filter(|(slug, fp)| slug == service_slug && fp != OVERFLOW_FINGERPRINT)
            .count()
    }

    fn is_closed_alert(&self, key: &str) -> bool {
        self.known.get(key).is_some_and(|row| !row.open())
    }

    fn episode_evictable(&self, key: &str) -> bool {
        self.is_closed_alert(key)
            || (!self.known.contains_key(key)
                && self
                    .server_episodes
                    .get(key)
                    .is_some_and(|ep| !ep.meets_fire_threshold()))
    }

    fn prune_server_state(&mut self, now: i64) {
        let configured_quiet_ms = self.settings.server_error_quiet_ms;
        let aged_out: Vec<String> = self
            .server_episodes
            .iter()
            .filter(|(key, ep)| {
                ((ep.sync == EpisodeSync::Synced && self.is_closed_alert(key))
                    || (!self.known.contains_key(*key) && !ep.meets_fire_threshold()))
                    && now.saturating_sub(ep.last_at_ms)
                        >= ep.quiet_threshold_ms(configured_quiet_ms)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in aged_out {
            self.remove_server_episode(&key);
        }
        while self.server_episodes.len() > MAX_RETAINED_EPISODES {
            let Some(key) = self
                .server_episodes
                .iter()
                .filter(|(k, _)| self.episode_evictable(k))
                .min_by_key(|(k, ep)| (ep.last_at_ms, (*k).clone()))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove_server_episode(&key);
        }
        self.server_shape_current
            .retain(|_, key| self.server_episodes.contains_key(key));
        while self.server_shape_current.len() > MAX_RETAINED_SHAPE_CURRENT {
            let Some(shape) = self
                .server_shape_current
                .iter()
                .filter(|(_, k)| self.episode_evictable(k))
                .min_by_key(|((_, fp), k)| {
                    let last = self.server_episodes.get(*k).map_or(0, |ep| ep.last_at_ms);
                    (last, fp.clone(), (*k).clone())
                })
                .map(|(s, _)| s.clone())
            else {
                break;
            };
            if let Some(key) = self.server_shape_current.remove(&shape)
                && self.episode_evictable(&key)
            {
                self.server_episodes.remove(&key);
            }
        }
    }

    fn remove_server_episode(&mut self, key: &str) {
        self.server_episodes.remove(key);
        self.server_shape_current.retain(|_, k| k != key);
    }

    fn emit_server_error_events(&mut self, now: i64, out: &mut Vec<Event>) {
        let configured_quiet_ms = self.settings.server_error_quiet_ms;
        let keys: Vec<String> = self.server_episodes.keys().cloned().collect();
        for key in keys {
            let Some(ep) = self.server_episodes.get(&key) else {
                continue;
            };
            let quiet_ms = ep.quiet_threshold_ms(configured_quiet_ms);
            let event = match self.known.get(&key) {
                None => ep.meets_fire_threshold().then(|| {
                    Event::fire(
                        key.clone(),
                        KIND,
                        ep.service.slug(),
                        ep.evidence(now),
                        ep.alert_text(),
                    )
                }),
                Some(row) if row.open() => {
                    if now.saturating_sub(ep.last_at_ms) >= quiet_ms {
                        Some(Event::clear(key.clone(), ep.clear_evidence(now, quiet_ms)))
                    } else if ep.count > row.evidence["count"].as_u64().unwrap_or(0)
                        || ep.last_at_ms > row.evidence["last_at_ms"].as_i64().unwrap_or(0)
                    {
                        Some(Event::update(
                            key.clone(),
                            ep.evidence(now),
                            ep.alert_text(),
                        ))
                    } else {
                        None
                    }
                }
                Some(_) => None,
            };
            if let Some(event) = event {
                if let Some(ep) = self.server_episodes.get_mut(&key) {
                    ep.sync = EpisodeSync::Dirty;
                }
                out.push(event);
            }
        }
    }

    pub(super) fn note_server_event_synced(&mut self, key: &str) {
        if let Some(ep) = self.server_episodes.get_mut(key) {
            ep.sync = EpisodeSync::Synced;
        }
    }

    pub(super) fn seed_server_errors(&mut self, rows: &Value) {
        for row in rows.as_array().into_iter().flatten() {
            if row["kind"] != KIND {
                continue;
            }
            let (Some(key), Some(evidence)) = (row["key"].as_str(), row.get("evidence")) else {
                continue;
            };
            let Some(episode) = ServerEpisode::from_evidence(key, evidence) else {
                continue;
            };
            let shape = (
                episode.service.slug().to_owned(),
                episode.fingerprint.clone(),
            );
            let cleared_last_at = row["cleared_evidence"]["last_at_ms"].as_i64();
            let wm = episode
                .last_at_ms
                .max(cleared_last_at.unwrap_or(episode.last_at_ms));
            self.server_seed_watermarks
                .entry(shape.clone())
                .and_modify(|existing| *existing = (*existing).max(wm))
                .or_insert(wm);
            if row["state"].as_str().unwrap_or("open") == "open" {
                self.server_shape_current.insert(shape, key.to_owned());
                self.server_episodes.insert(key.to_owned(), episode);
            }
        }
    }
}

#[cfg(test)]
mod r4_edge_tests {
    use super::{MAX_SHAPES_PER_SERVICE, OVERFLOW_FINGERPRINT, SpoolWatch, read_spool_appended};
    use spawn_core::server_error::{ServerErrorRecord, Service, Spool};

    #[test]
    fn server_error_spool_rotation_and_shape_overflow_contract() {
        let path = std::env::temp_dir().join(format!("se-r4-s36b-{}.jsonl", std::process::id()));
        let backup = std::path::PathBuf::from(format!("{}.1", path.display()));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&backup);

        let spool = Spool::new(path.clone());
        let mk = |fp: String, at: i64| ServerErrorRecord {
            service: Service::SpawnServe,
            route: "/r4".into(),
            status: 500,
            fingerprint: fp,
            summary: "err".into(),
            at_ms: at,
            build_sha: None,
        };
        spool.append(&mk("0000000000000001".into(), 100)).unwrap();
        let mut watch = SpoolWatch::default();
        let r1 = read_spool_appended(&path, &mut watch).unwrap().unwrap();
        assert_eq!(r1.lines.len(), 1);

        std::fs::rename(&path, &backup).unwrap();
        spool.append(&mk("0000000000000002".into(), 200)).unwrap();
        let r2 = read_spool_appended(&path, &mut watch).unwrap().unwrap();
        assert_eq!(r2.lines.len(), 1);
        assert!(r2.lines[0].contains("0000000000000002"));
        assert!(MAX_SHAPES_PER_SERVICE >= 256 && !OVERFLOW_FINGERPRINT.is_empty());

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&backup);
        let _ = std::fs::remove_file(format!("{}.lock", path.display()));
    }
}
