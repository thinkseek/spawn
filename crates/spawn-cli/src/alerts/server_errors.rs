//! `server_error`: the deduplicated alert condition for redacted server
//! HTTP `>= 500` responses and caught panics.
//!
//! The two serving binaries (`spawn serve` and `spawn-node-gateway`) append
//! one redacted [`spawn_core::server_error::ServerErrorRecord`] per captured
//! error to the JSONL spool named by
//! [`spawn_core::server_error::ENV_LOG_PATH`] (default
//! `$HOME/.local/share/spawn-rsi/server-errors.jsonl`). This step tails that
//! file with the same bounded, rotation-aware reader as the PostgreSQL log
//! watch ([`super::postgres_log`]), folds records into one aggregate per
//! `(service, fingerprint)` shape, and emits:
//!
//! - one `server_error` `Fire` per shape the store has never held, with key
//!   `server_error:<service>:<fingerprint>` and evidence carrying the count,
//!   first/last time, route, status, a redacted sample and the build SHA;
//! - one `alert.updated` per later record of an already-open shape (the
//!   aggregate grows; nothing new is told);
//! - a `Clear` when the shape has been silent for
//!   `SPAWN_ALERT_SERVER_ERROR_QUIET_SECS` (default 1800), or when the
//!   service's spool shows a newer build SHA whose newest record postdates
//!   the shape's last occurrence (a redeploy that moved past the error).
//!
//! The key is stable by design, so the store's one-`alert.fired`-per-key
//! rule means a shape fires once per database lifetime and accumulates via
//! updates; after a clear a recurrence stays in the spool and in the alert
//! history but cannot fire a second row, exactly as the issue's stable key
//! requires.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::{Value, json};
use spawn_core::server_error::{self, ServerErrorRecord, Service};

use super::state::{Event, Monitor};

/// The alert kind every event this module emits carries.
pub(super) const KIND: &str = "server_error";

/// On start, the last part of the spool is read, not all of it.
const SPOOL_TAIL_BYTES: u64 = 1024 * 1024;

/// The most one reading takes from a spool that grew a lot.
const SPOOL_READ_LIMIT: u64 = 4 * 1024 * 1024;

/// Maximum characters of the redacted sample put in the one-line alert text
/// (the evidence keeps the full bounded sample).
const TEXT_SAMPLE_CHARS: usize = 200;

/// Build the stable alert key for one record's service and fingerprint.
pub(super) fn alert_key(service: Service, fingerprint: &str) -> String {
    format!("{KIND}:{}:{fingerprint}", service.slug())
}

/// One aggregated error shape `(service, fingerprint)` as the step folds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ServerErrorAgg {
    /// The service that produced the records.
    pub(super) service: Service,
    /// The stable 16-hex fingerprint of the normalized shape.
    pub(super) fingerprint: String,
    /// Records folded into this aggregate (seed baseline plus new reads).
    pub(super) count: u64,
    /// Capture time of the oldest folded record, Unix milliseconds.
    pub(super) first_at_ms: i64,
    /// Capture time of the newest folded record, Unix milliseconds.
    pub(super) last_at_ms: i64,
    /// The newest record's sanitized route.
    pub(super) route: String,
    /// The newest record's HTTP status.
    pub(super) status: u16,
    /// The newest record's redacted, bounded summary (the sample).
    pub(super) sample: String,
    /// The newest record's build SHA, when the build supplied one.
    pub(super) build_sha: Option<String>,
}

impl ServerErrorAgg {
    /// An empty aggregate the first folded record fills.
    fn empty(service: Service, fingerprint: String) -> Self {
        Self {
            service,
            fingerprint,
            count: 0,
            first_at_ms: 0,
            last_at_ms: 0,
            route: String::new(),
            status: 500,
            sample: String::new(),
            build_sha: None,
        }
    }

    /// Rebuild an aggregate from a seeded alert row's evidence (the latest
    /// `alert.updated` evidence the store holds).
    fn from_evidence(key: &str, evidence: &Value) -> Option<Self> {
        let service = Service::from_slug(evidence["service"].as_str()?)?;
        let fingerprint = evidence["fingerprint"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| key.split(':').nth(2).map(str::to_owned))?;
        Some(Self {
            service,
            fingerprint,
            count: evidence["count"].as_u64().unwrap_or(1).max(1),
            first_at_ms: evidence["first_at_ms"].as_i64().unwrap_or(0),
            last_at_ms: evidence["last_at_ms"].as_i64().unwrap_or(0),
            route: evidence["route"].as_str().unwrap_or("/").to_owned(),
            status: u16::try_from(evidence["status"].as_u64().unwrap_or(500)).unwrap_or(500),
            sample: evidence["sample"].as_str().unwrap_or("").to_owned(),
            build_sha: evidence["build_sha"].as_str().map(str::to_owned),
        })
    }

    /// Fold one spool record into the aggregate.
    ///
    /// During the first tail reconciliation (`reconcile`), records at or
    /// before the seeded snapshot's `last_at_ms` are the overlap the previous
    /// loop already counted in the alert row's evidence; they refresh nothing.
    /// Every other record increments the count and advances the newest fields.
    fn merge(&mut self, record: &ServerErrorRecord, reconcile: bool) {
        if reconcile && self.count > 0 && record.at_ms <= self.last_at_ms {
            return;
        }
        if self.count == 0 {
            // The first folded record establishes both bounds and the newest
            // fields; `min` against the zero baseline would otherwise pin
            // `first_at_ms` to the Unix epoch.
            self.count = 1;
            self.first_at_ms = record.at_ms;
            self.last_at_ms = record.at_ms;
            self.route.clone_from(&record.route);
            self.status = record.status;
            self.sample.clone_from(&record.summary);
            self.build_sha.clone_from(&record.build_sha);
            return;
        }
        self.count = self.count.saturating_add(1);
        self.first_at_ms = self.first_at_ms.min(record.at_ms);
        if record.at_ms >= self.last_at_ms {
            self.last_at_ms = record.at_ms;
            self.route.clone_from(&record.route);
            self.status = record.status;
            self.sample.clone_from(&record.summary);
            self.build_sha.clone_from(&record.build_sha);
        }
    }

    /// The alert key this aggregate owns.
    pub(super) fn key(&self) -> String {
        alert_key(self.service, &self.fingerprint)
    }

    /// The evidence written on fire/update/clear: the full aggregate plus the
    /// reading time on the database clock.
    fn evidence(&self, now: i64) -> Value {
        json!({
            "service": self.service.slug(),
            "fingerprint": self.fingerprint,
            "count": self.count,
            "first_at_ms": self.first_at_ms,
            "last_at_ms": self.last_at_ms,
            "route": self.route,
            "status": self.status,
            "sample": self.sample,
            "build_sha": self.build_sha,
            "reading_ms": now,
        })
    }

    /// The one-line person-facing text. The sample's whitespace is folded so
    /// a panic message with newlines stays one `spawn alerts` line, and the
    /// sample is character-bounded.
    fn alert_text(&self) -> String {
        let sample = self.sample.split_whitespace().collect::<Vec<_>>().join(" ");
        let sample = truncate_chars(&sample, TEXT_SAMPLE_CHARS);
        let build = self
            .build_sha
            .as_deref()
            .map(|sha| format!(" build {sha}"))
            .unwrap_or_default();
        format!(
            "{} server error {} on {}: {} ({} occurrence(s), fingerprint {}{})",
            self.service.slug(),
            self.status,
            self.route,
            sample,
            self.count,
            self.fingerprint,
            build,
        )
    }
}

/// The newest build SHA one service's spool records name, with the time of
/// the record that named it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BuildSeen {
    /// The build SHA (`SPAWN_BUILD_SHA` of the capturing binary).
    pub(super) sha: String,
    /// Capture time of the newest record carrying this service's newest SHA.
    pub(super) at_ms: i64,
}

impl BuildSeen {
    /// Whether `(sha, at_ms)` is newer than this seen build (ties break on
    /// the SHA text so the map has a deterministic winner).
    fn is_newer_than(&self, sha: &str, at_ms: i64) -> bool {
        at_ms > self.at_ms || (at_ms == self.at_ms && sha > self.sha.as_str())
    }
}

/// The JSONL tail cursor for the server-error spool, mirroring
/// [`super::state::LogWatch`] but without the crash-specific fields.
#[derive(Debug, Clone)]
pub(super) struct SpoolWatch {
    /// Byte offset already read.
    pub(super) offset: u64,
    /// Whether the tail seat (last 1 MiB on first open) has been taken.
    pub(super) seated: bool,
    /// The incomplete line waiting for its newline.
    pub(super) carry: String,
    /// Whether the current read error has already been said in the loop log.
    pub(super) said: bool,
    /// Whether the first (tail-reconciliation) read is still pending.
    pub(super) first_read: bool,
}

impl SpoolWatch {
    /// A fresh watch at the start of the file cursor logic.
    pub(super) fn new() -> Self {
        Self {
            offset: 0,
            seated: false,
            carry: String::new(),
            said: false,
            first_read: true,
        }
    }
}

impl Default for SpoolWatch {
    fn default() -> Self {
        Self::new()
    }
}

/// Keep at most `max` Unicode characters of `text`.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        text.chars().take(max).collect()
    }
}

/// The bytes appended to `path` since the last reading, as complete lines
/// plus whether more than one read limit was left. A missing file is
/// `Ok(None)`: a spool that does not exist yet is the normal state and is
/// not logged.
fn read_spool_appended(
    path: &Path,
    watch: &mut SpoolWatch,
) -> Result<Option<(String, bool)>, String> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let length = file.metadata().map_err(|error| error.to_string())?.len();
    if !watch.seated {
        watch.offset = length.saturating_sub(SPOOL_TAIL_BYTES);
        watch.seated = true;
    }
    if length < watch.offset {
        // Rotated or truncated (the spool rotates to `<file>.1`): read the
        // new active file from its start.
        watch.offset = 0;
        watch.carry.clear();
    }
    if length == watch.offset {
        return Ok(None);
    }
    let start = length.saturating_sub(SPOOL_READ_LIMIT).max(watch.offset);
    if start > watch.offset {
        // Too far behind: skip ahead, and say nothing about what was skipped.
        watch.offset = start;
        watch.carry.clear();
    }
    file.seek(SeekFrom::Start(watch.offset))
        .map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    file.take(SPOOL_READ_LIMIT)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    watch.offset = watch.offset.saturating_add(bytes.len() as u64);
    let truncated = watch.offset < length;
    watch.carry.push_str(&String::from_utf8_lossy(&bytes));
    // A line the reading cut waits for its end in the next one.
    let complete = match watch.carry.rfind('\n') {
        Some(at) => {
            let text = watch.carry[..=at].to_string();
            watch.carry = watch.carry[at + 1..].to_string();
            text
        }
        None => String::new(),
    };
    Ok(Some((complete, truncated)))
}

impl Monitor {
    /// Read the server-error spool's appended lines and fold them into the
    /// aggregates, emitting one Fire per new shape and one Update per
    /// grown open shape. Never fails the pass: an unreadable spool is said
    /// once in `lines` and retried next check.
    pub(super) fn read_server_errors(
        &mut self,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let Some(path) = self.settings.server_error_log.clone() else {
            return;
        };
        let read = read_spool_appended(&path, &mut self.server_error_watch);
        let (text, truncated) = match read {
            Ok(Some(read)) => read,
            Ok(None) => {
                self.server_error_watch.said = false;
                return;
            }
            Err(error) => {
                if !self.server_error_watch.said {
                    self.server_error_watch.said = true;
                    lines.push(format!("alerts: {}: {error}", path.display()));
                }
                return;
            }
        };
        self.server_error_watch.said = false;
        let reconcile = self.server_error_watch.first_read;
        self.server_error_watch.first_read = false;
        self.fold_server_text(now, &text, reconcile, out);
        if truncated {
            lines.push(format!(
                "alerts: {} grew more than the step reads at once; the rest is read next time",
                path.display()
            ));
        }
    }

    /// Fold the complete lines of one spool reading.
    fn fold_server_text(&mut self, now: i64, text: &str, reconcile: bool, out: &mut Vec<Event>) {
        // Deterministic event order: keys sorted, one event per shape.
        let mut changed: BTreeSet<String> = BTreeSet::new();
        for line in text.lines() {
            let Some(record) = server_error::parse_record_line(line) else {
                continue;
            };
            let key = alert_key(record.service, &record.fingerprint);
            if self.fold_server_record(&record, reconcile) {
                changed.insert(key);
            }
        }
        for key in changed {
            let Some(agg) = self.server_errors.get(&key) else {
                continue;
            };
            let evidence = agg.evidence(now);
            let text = agg.alert_text();
            match self.known.get(&key) {
                None => out.push(Event::Fire {
                    key,
                    kind: KIND,
                    subject: agg.service.slug().to_string(),
                    evidence,
                    text,
                    notice: false,
                }),
                Some(row) if row.open() => out.push(Event::Update {
                    key,
                    evidence,
                    text,
                }),
                // A cleared (or otherwise non-open) row keeps the stable key
                // for the database lifetime: the store refuses a second fire,
                // so a recurrence only grows the spool/aggregate history.
                Some(_) => {}
            }
        }
    }

    /// Fold one record into its aggregate and the service build map. Returns
    /// whether the aggregate changed (a non-overlap record was counted).
    fn fold_server_record(&mut self, record: &ServerErrorRecord, reconcile: bool) -> bool {
        let key = alert_key(record.service, &record.fingerprint);
        let is_new_agg = !self.server_errors.contains_key(&key);
        let agg = self
            .server_errors
            .entry(key)
            .or_insert_with(|| ServerErrorAgg::empty(record.service, record.fingerprint.clone()));
        let before = agg.count;
        agg.merge(record, reconcile);
        let changed = is_new_agg || agg.count != before;
        if let Some(sha) = &record.build_sha {
            let service = record.service.slug().to_owned();
            let replace = self
                .server_builds
                .get(&service)
                .is_none_or(|seen| seen.is_newer_than(sha, record.at_ms));
            if replace {
                self.server_builds.insert(
                    service,
                    BuildSeen {
                        sha: sha.clone(),
                        at_ms: record.at_ms,
                    },
                );
            }
        }
        changed
    }

    /// Clear open `server_error` shapes whose newest record is at least
    /// `SPAWN_ALERT_SERVER_ERROR_QUIET_SECS` old.
    pub(super) fn quiet_server_errors(&self, now: i64, out: &mut Vec<Event>) {
        let quiet_ms = self.settings.server_error_quiet_ms;
        for (key, agg) in &self.server_errors {
            let Some(row) = self.known.get(key) else {
                continue;
            };
            if !row.open() {
                continue;
            }
            let quiet = now.saturating_sub(agg.last_at_ms);
            if quiet < quiet_ms {
                continue;
            }
            out.push(Event::Clear {
                key: key.clone(),
                evidence: json!({
                    "reason": "quiet",
                    "quiet_secs": quiet / 1000,
                    "quiet_threshold_secs": quiet_ms / 1000,
                    "last_at_ms": agg.last_at_ms,
                    "count": agg.count,
                    "route": agg.route,
                    "status": agg.status,
                    "reading_ms": now,
                }),
            });
        }
    }

    /// Clear open shapes whose own newest build is older than the newest
    /// build any record of the same service names, when that newer build's
    /// record postdates the shape's last occurrence: a clean newer build
    /// moved past the error. Same-SHA and later-recurrence shapes stay open.
    pub(super) fn supersede_server_errors(&self, now: i64, out: &mut Vec<Event>) {
        for (key, agg) in &self.server_errors {
            let Some(row) = self.known.get(key) else {
                continue;
            };
            if !row.open() {
                continue;
            }
            let Some(newest) = self.server_builds.get(agg.service.slug()) else {
                continue;
            };
            let Some(agg_sha) = agg.build_sha.as_deref() else {
                continue;
            };
            if agg_sha == newest.sha {
                continue;
            }
            if agg.last_at_ms >= newest.at_ms {
                continue;
            }
            out.push(Event::Clear {
                key: key.clone(),
                evidence: json!({
                    "reason": "newer_build",
                    "previous_build_sha": agg_sha,
                    "build_sha": newest.sha,
                    "last_at_ms": agg.last_at_ms,
                    "newer_build_at_ms": newest.at_ms,
                    "count": agg.count,
                    "route": agg.route,
                    "status": agg.status,
                    "reading_ms": now,
                }),
            });
        }
    }

    /// Rebuild the aggregates and build map from the `server_error` alert rows
    /// the loop starts with (oldest first; one current row per stable key).
    /// Called from [`super::start::Monitor::seed_rows`] after every row is in
    /// `known`.
    pub(super) fn seed_server_errors(&mut self, rows: &Value) {
        for row in rows.as_array().into_iter().flatten() {
            if row["kind"] != KIND {
                continue;
            }
            let Some(key) = row["key"].as_str() else {
                continue;
            };
            let Some(evidence) = row.get("evidence") else {
                continue;
            };
            let Some(agg) = ServerErrorAgg::from_evidence(key, evidence) else {
                continue;
            };
            if let Some(sha) = evidence["build_sha"].as_str() {
                let at_ms = evidence["last_at_ms"].as_i64().unwrap_or(0);
                let service = agg.service.slug().to_owned();
                let replace = self
                    .server_builds
                    .get(&service)
                    .is_none_or(|seen| seen.is_newer_than(sha, at_ms));
                if replace {
                    self.server_builds.insert(
                        service,
                        BuildSeen {
                            sha: sha.to_owned(),
                            at_ms,
                        },
                    );
                }
            }
            self.server_errors.insert(key.to_owned(), agg);
        }
    }
}
