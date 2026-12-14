//! `server_error`: the episode-based alert condition for redacted server
//! HTTP `>= 500` responses and caught panics.
//!
//! The two serving binaries (`spawn serve` and `spawn-node-gateway`) append
//! one redacted [`spawn_core::server_error::ServerErrorRecord`] per captured
//! error to the JSONL spool named by
//! [`spawn_core::server_error::ENV_LOG_PATH`] (the single resolver
//! [`spawn_core::server_error::resolve_spool_path`] defaults to
//! `$HOME/.local/share/spawn-rsi/server-errors.jsonl`). This step tails that
//! file with a `(device, inode, offset)` cursor and a raw-byte line carry,
//! folds records into *episodes* of one `(service, fingerprint)` shape, and
//! emits:
//!
//! - one `server_error` `Fire` per episode the store has never held, with
//!   the four-part key `server_error:<service>:<fingerprint>:<first_at_ms>`
//!   and evidence carrying the count, first/last time, route, status, a
//!   redacted sample and the build SHA;
//! - one `alert.updated` per later record of an open episode (the episode
//!   grows; nothing new is told);
//! - a `Clear` when the episode has been silent for
//!   `SPAWN_ALERT_SERVER_ERROR_QUIET_SECS` (default 1800).
//!
//! The key embeds the episode's first occurrence time, so a
//! fired → quiet-cleared → recurring episode is a *distinct* key and fires a
//! distinct alert row across restarts (the R1 three-part stable key could
//! never re-fire). On startup the alert rows are seeded back into the state:
//! every seeded generation (open or cleared) contributes an immutable
//! per-shape overlap watermark (its newest `last_at_ms`); the first tail
//! read skips records at or before that watermark so the previous loop's
//! count is not doubled, while a fresh monitor has no watermark and counts
//! two same-millisecond records as two.
//!
//! The number of distinct normal shapes tracked per service is capped at
//! [`MAX_SHAPES_PER_SERVICE`]; excess shapes are folded into one bounded
//! `overflow` episode per service. Every reading tick re-derives the desired
//! events from the episodes and the store's known rows, so a Fire/Update/
//! Clear whose `alert_record` failed transiently is retried even when the
//! spool is at EOF or unreadable. The explicit [`EpisodeSync`] marker is
//! moved to `Synced` only by the record flush's success path.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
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

/// Maximum size of an incomplete newline-free line kept in the byte carry.
/// An oversized partial line is discarded as junk and resynchronizes at the
/// next newline (real records are far smaller).
const MAX_CARRY_BYTES: usize = 64 * 1024;

/// Maximum distinct normal `(service, fingerprint)` episodes tracked per
/// service. Beyond this, new shapes fold into the single
/// [`OVERFLOW_FINGERPRINT`] bucket.
pub(super) const MAX_SHAPES_PER_SERVICE: usize = 256;

/// Stable fingerprint token of the per-service overflow bucket.
pub(super) const OVERFLOW_FINGERPRINT: &str = "overflow";

/// Hard upper bound on retained episode state (`server_episodes`) across all
/// services and shapes. Time-based pruning removes finished episodes first;
/// this is the backstop against a pathological backlog. Dirty/open episodes
/// are never evicted by the quiet GC (their Fire/Update/Clear must still
/// retry); the hard-cap trim only removes store-terminal episodes.
pub(super) const MAX_RETAINED_EPISODES: usize = 4_096;

/// Hard upper bound on retained `(service, fingerprint) -> episode key`
/// mappings (`server_shape_current`). The per-service admission cap keeps
/// the steady state far below this; the trim is a memory backstop.
pub(super) const MAX_RETAINED_SHAPE_CURRENT: usize = 1_024;

/// Build the four-part episode alert key. The embedded first-occurrence time
/// makes each quiet-gap-separated recurrence a distinct episode key.
pub(super) fn episode_key(service: Service, fingerprint: &str, first_at_ms: i64) -> String {
    format!("{KIND}:{}:{fingerprint}:{first_at_ms}", service.slug())
}

/// Parse an episode key into `(service, fingerprint, key-embedded first
/// time)`. Accepts both the four-part episode form and the legacy three-part
/// shape key (`server_error:<service>:<fingerprint>`) written by the first
/// R1 build, so seeded rows from an upgrade keep aligning with the store.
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
    if parts.next().is_some() {
        return None;
    }
    Some((service, fingerprint, first_at))
}

/// Explicit sync state of one episode's desired event versus the alert
/// store. The emission decision is derived from the store's known rows; this
/// marker makes the dirty/pending state explicit and is asserted by tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EpisodeSync {
    /// A Fire/Update/Clear for this episode is pending, or its last store
    /// write failed transiently; the next reading tick regenerates it.
    Dirty,
    /// The latest desired event was accepted by `alert_record` (`Ok`).
    Synced,
}

/// One alert episode: a continuous run of records for one
/// `(service, fingerprint)` shape, split from the next run by a quiet gap
/// of at least `SPAWN_ALERT_SERVER_ERROR_QUIET_SECS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ServerEpisode {
    /// The episode's alert key (four-part for new episodes, legacy for
    /// seeded R1 rows).
    pub(super) key: String,
    /// The service that produced the records.
    pub(super) service: Service,
    /// The stable fingerprint of the normalized shape, or
    /// [`OVERFLOW_FINGERPRINT`] for the bounded excess bucket.
    pub(super) fingerprint: String,
    /// Capture time of the oldest record in this episode, Unix milliseconds.
    pub(super) first_at_ms: i64,
    /// Immutable startup overlap watermark for a seeded episode: records at
    /// or before this time were already counted by the seeded row.
    pub(super) seed_last_at_ms: Option<i64>,
    /// Records folded into this episode (seed baseline plus new reads).
    pub(super) count: u64,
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
    /// Whether this is the per-service overflow bucket.
    pub(super) overflow: bool,
    /// Whether the latest desired event has been acknowledged by the store.
    pub(super) sync: EpisodeSync,
}

impl ServerEpisode {
    /// A new episode for the first record of a shape.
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

    /// Rebuild an episode from a seeded alert row's evidence (the latest
    /// fire/update evidence the store holds). The row is already in the
    /// store, so the episode starts [`EpisodeSync::Synced`].
    fn from_evidence(key: &str, evidence: &Value) -> Option<Self> {
        let (key_service, key_fingerprint, key_first_at) = parse_episode_key(key)?;
        let service =
            Service::from_slug(evidence["service"].as_str().unwrap_or(key_service.slug()))?;
        let fingerprint = evidence["fingerprint"]
            .as_str()
            .map(str::to_owned)
            .filter(|value| !value.is_empty())
            .unwrap_or(key_fingerprint);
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

    /// Fold one spool record into the episode. The caller has already
    /// applied the startup watermark and the quiet-gap episode split.
    fn merge(&mut self, record: &ServerErrorRecord) {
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

    /// The evidence written on fire/update: the full episode plus the
    /// reading time on the database clock.
    fn evidence(&self, now: i64) -> Value {
        json!({
            "service": self.service.slug(),
            "fingerprint": self.fingerprint,
            "episode_key": self.key,
            "count": self.count,
            "first_at_ms": self.first_at_ms,
            "last_at_ms": self.last_at_ms,
            "route": self.route,
            "status": self.status,
            "sample": self.sample,
            "build_sha": self.build_sha,
            "overflow": self.overflow,
            "reading_ms": now,
        })
    }

    /// The evidence written on the quiet clear.
    fn clear_evidence(&self, now: i64, quiet_ms: i64) -> Value {
        json!({
            "reason": "quiet",
            "quiet_secs": quiet_ms / 1000,
            "quiet_threshold_secs": quiet_ms / 1000,
            "episode_key": self.key,
            "first_at_ms": self.first_at_ms,
            "last_at_ms": self.last_at_ms,
            "count": self.count,
            "route": self.route,
            "status": self.status,
            "overflow": self.overflow,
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
        if self.overflow {
            format!(
                "{} server error {} on {}: {} ({} occurrence(s) folded into the overflow bucket \
                 for shapes beyond {MAX_SHAPES_PER_SERVICE}; fingerprint {OVERFLOW_FINGERPRINT}{build})",
                self.service.slug(),
                self.status,
                self.route,
                sample,
                self.count,
            )
        } else {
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
}

/// Whether the spool tail has completed its initial startup reconciliation pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SpoolReadPhase {
    Startup,
    Steady,
}

/// The JSONL tail cursor for the server-error spool.
#[derive(Debug, Clone)]
pub(super) struct SpoolWatch {
    /// Device id of the active generation the cursor is seated on.
    pub(super) dev: u64,
    /// Inode of the active generation the cursor is seated on.
    pub(super) ino: u64,
    /// Byte offset consumed in the active generation.
    pub(super) offset: u64,
    /// Whether the tail seat (last 1 MiB on first open) has been taken.
    pub(super) seated: bool,
    /// Raw bytes of the incomplete line waiting for its newline (never
    /// partially decoded as UTF-8).
    pub(super) carry: Vec<u8>,
    /// Whether the current read error has already been said in the loop log.
    pub(super) said: bool,
    /// Whether the first (startup reconciliation) read is still pending.
    pub(super) phase: SpoolReadPhase,
}

impl SpoolWatch {
    /// A fresh watch at the start of the cursor logic.
    pub(super) fn new() -> Self {
        Self {
            dev: 0,
            ino: 0,
            offset: 0,
            seated: false,
            carry: Vec::new(),
            said: false,
            phase: SpoolReadPhase::Startup,
        }
    }
}

impl Default for SpoolWatch {
    fn default() -> Self {
        Self::new()
    }
}

/// One successful tail read: complete lines decoded per line and a flag
/// saying the per-pass byte limit left unread bytes.
#[derive(Debug)]
pub(super) struct SpoolRead {
    /// Complete newline-terminated lines (invalid UTF-8 lines are skipped).
    pub(super) lines: Vec<String>,
    /// Whether more bytes remain beyond the read limit.
    pub(super) truncated: bool,
    /// Non-fatal diagnostics for best-effort sidecar reads (e.g. an
    /// unreadable `<spool>.1` rotation backup). The active spool ingestion
    /// always proceeds; the caller surfaces these once per pass as loop lines.
    pub(super) warnings: Vec<String>,
}

/// Keep at most `max` Unicode characters of `text`.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        text.chars().take(max).collect()
    }
}

/// Read the bytes appended to `path` since the watch's cursor and return the
/// complete newline-delimited lines.
///
/// The cursor is `(dev, ino, offset)`. When the active generation's identity
/// changes (the writer renames a full file to `<path>.1` and creates a fresh
/// active file) or its length shrinks below the offset, the reader first
/// drains the saved cursor tail from the sibling `.1` when that file carries
/// the saved `(dev, ino)` identity, then seats the cursor on the new active
/// generation at offset zero. Partial lines stay as raw bytes in
/// `watch.carry`; a newline-free carry over [`MAX_CARRY_BYTES`] is discarded
/// as oversized junk. A missing file is `Ok(None)`: the spool that does not
/// exist yet is the normal state and is not logged.
#[allow(clippy::too_many_lines)] // cold-.1 drain, rotation and carry share one read state machine
pub(super) fn read_spool_appended(
    path: &Path,
    watch: &mut SpoolWatch,
) -> Result<Option<SpoolRead>, String> {
    let mut active = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let active_meta = active.metadata().map_err(|error| error.to_string())?;
    let mut active_dev = active_meta.dev();
    let mut active_ino = active_meta.ino();
    let mut active_len = active_meta.len();

    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut truncated = false;
    // Non-fatal sidecar-read diagnostics surfaced to the loop log (e.g. an
    // unreadable `<spool>.1` rotation backup); the active spool read proceeds.
    let mut warnings: Vec<String> = Vec::new();

    if !watch.seated {
        // R3 P1#2: a fresh cursor (monitor cold start / first read) seats on
        // the active generation's tail, but a rotation may have happened
        // while the monitor was down and the previous generation now lives
        // in `<path>.1`. Drain that backup from offset 0 FIRST so its
        // records enter the fold in generation order; the startup seed
        // watermarks reconcile records PostgreSQL has already recorded.
        //
        // R4 P1#1: the active open above and the backup open here can
        // straddle a writer rotation — the active fd may already name the
        // generation the rename just moved to `<path>.1`, so both paths
        // stat the SAME `(dev, ino)`. Folding `.1` from zero and then the
        // active tail would count one generation twice. Snapshot the pair
        // with bounded re-opens until the identities differ (the common
        // race then drains the old generation from `.1` and seats on the
        // new active); if they stay aliased (persistent hardlink/same
        // file), skip the backup and fold the active generation only.
        //
        // Issue #465: an unreadable `<spool>.1` (e.g. manually mismatched
        // permissions -> EACCES, or an unreadable fd) is a NON-fatal warning:
        // the active spool ingestion must never be blocked by the rotation
        // backup. Identity is compared from fstat BEFORE reading the backup
        // bytes so an aliased generation is never read twice.
        let backup = server_error::backup_path(path);
        let mut cold_backup: Option<Vec<u8>> = None;
        for attempt in 0..3u32 {
            let backup_file = match File::open(&backup) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => {
                    warnings.push(format!(
                        "alerts: rotation backup {} is unreadable ({error}); draining the active \
                         spool only",
                        backup.display()
                    ));
                    break;
                }
            };
            let backup_meta = match backup_file.metadata() {
                Ok(meta) => meta,
                Err(error) => {
                    warnings.push(format!(
                        "alerts: rotation backup {} fstat failed ({error}); draining the active \
                         spool only",
                        backup.display()
                    ));
                    break;
                }
            };
            let backup_dev = backup_meta.dev();
            let backup_ino = backup_meta.ino();
            let backup_len = backup_meta.len();
            if (backup_dev, backup_ino) != (active_dev, active_ino) {
                // Distinct generations: `.1` is the previous generation. Read
                // its bounded prefix; a read failure degrades to a warning
                // rather than blocking the active generation.
                let mut cold = Vec::new();
                if let Err(error) = backup_file.take(SPOOL_READ_LIMIT).read_to_end(&mut cold) {
                    warnings.push(format!(
                        "alerts: rotation backup {} read failed ({error}); draining the active \
                         spool only",
                        backup.display()
                    ));
                    break;
                }
                if (cold.len() as u64) < backup_len {
                    truncated = true;
                }
                cold_backup = Some(cold);
                break;
            }
            if attempt == 2 {
                // Persistent alias: one generation must never be folded twice.
                break;
            }
            // Aliased snapshot: our active fd predates the rotation. Re-open
            // the active path to adopt the current generation and retry.
            match File::open(path) {
                Ok(new_active) => {
                    let new_meta = new_active.metadata().map_err(|error| error.to_string())?;
                    active_dev = new_meta.dev();
                    active_ino = new_meta.ino();
                    active_len = new_meta.len();
                    active = new_active;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // The active path vanished between opens; keep the fd
                    // opened at the top of the function and let the bounded
                    // snapshot loop take its next attempt.
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        if let Some(cold) = cold_backup
            && !cold.is_empty()
        {
            chunks.push(cold);
        }
        watch.dev = active_dev;
        watch.ino = active_ino;
        watch.offset = active_len.saturating_sub(SPOOL_TAIL_BYTES);
        watch.seated = true;
    }

    let rotated = watch.dev != active_dev || watch.ino != active_ino || active_len < watch.offset;

    if rotated {
        // The previous active generation was rotated to `<path>.1` (or the
        // file was truncated/replaced). Drain its unread tail from the
        // backup only when the backup is exactly the generation the cursor
        // was seated on.
        let backup = server_error::backup_path(path);
        if let Ok(backup_file) = File::open(&backup)
            && let Ok(backup_meta) = backup_file.metadata()
            && backup_meta.dev() == watch.dev
            && backup_meta.ino() == watch.ino
        {
            let old_len = backup_meta.len();
            let start = watch.offset.min(old_len);
            if start < old_len {
                let mut backup_reader = backup_file;
                backup_reader
                    .seek(SeekFrom::Start(start))
                    .map_err(|error| error.to_string())?;
                let mut tail = Vec::new();
                backup_reader
                    .take(SPOOL_READ_LIMIT)
                    .read_to_end(&mut tail)
                    .map_err(|error| error.to_string())?;
                if start.saturating_add(tail.len() as u64) < old_len {
                    truncated = true;
                }
                chunks.push(tail);
            }
        }
        // Seat the cursor on the new active generation from its start.
        watch.dev = active_dev;
        watch.ino = active_ino;
        watch.offset = 0;
    }

    if !rotated && active_len == watch.offset && chunks.is_empty() {
        return if warnings.is_empty() {
            Ok(None)
        } else {
            // A best-effort sidecar warning (e.g. an unreadable `.1`) must
            // still reach the loop log even when the active spool has no new
            // bytes this pass.
            Ok(Some(SpoolRead {
                lines: Vec::new(),
                truncated,
                warnings,
            }))
        };
    }

    // Read the active generation from the cursor (or from zero after a
    // rotation). Skip ahead if the reader is more than the read limit behind.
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
        .map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    active
        .take(SPOOL_READ_LIMIT)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    watch.offset = watch.offset.saturating_add(bytes.len() as u64);
    if watch.offset < active_len {
        truncated = true;
    }
    chunks.push(bytes);

    // Feed raw chunks through the byte carry and split complete lines.
    for chunk in chunks {
        watch.carry.extend_from_slice(&chunk);
    }
    let mut lines = Vec::new();
    while let Some(newline) = watch.carry.iter().position(|byte| *byte == b'\n') {
        let line_bytes = &watch.carry[..newline];
        if let Ok(text) = std::str::from_utf8(line_bytes) {
            let text = text.trim_end_matches('\r');
            if !text.is_empty() {
                lines.push(text.to_owned());
            }
        }
        watch.carry.drain(..=newline);
    }
    if watch.carry.len() > MAX_CARRY_BYTES {
        // Oversized newline-free junk: drop it and resynchronize at the
        // next newline rather than growing memory without bound.
        watch.carry.clear();
    }
    Ok(Some(SpoolRead {
        lines,
        truncated,
        warnings,
    }))
}

impl Monitor {
    /// Read the server-error spool's appended lines, fold them into episodes,
    /// and derive the desired Fire/Update/Clear events. Never fails the pass:
    /// an unreadable spool is said once in `lines` and retried next check.
    /// Event derivation runs on every tick so unsynced events retry even at
    /// spool EOF.
    pub(super) fn read_server_errors(
        &mut self,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        // R3 P1#4: bound retained episode/shape state on every tick, even
        // when the spool is missing or at EOF. Finished episodes past the
        // quiet window are reclaimed before folding/emitting.
        self.prune_server_state(now);
        if let Some(path) = self.settings.server_error_log.clone() {
            match read_spool_appended(&path, &mut self.server_error_watch) {
                Ok(Some(read)) => {
                    self.server_error_watch.said = false;
                    let reconcile = self.server_error_watch.phase == SpoolReadPhase::Startup;
                    self.server_error_watch.phase = SpoolReadPhase::Steady;
                    self.fold_server_lines(&read.lines, reconcile);
                    // Best-effort sidecar warnings (e.g. an unreadable `.1`)
                    // are logged but never block active-spool ingestion.
                    lines.extend(read.warnings);
                    if read.truncated {
                        lines.push(format!(
                            "alerts: {} grew more than the step reads at once; the rest is read next time",
                            path.display()
                        ));
                    }
                }
                Ok(None) => {
                    self.server_error_watch.said = false;
                }
                Err(error) => {
                    if !self.server_error_watch.said {
                        self.server_error_watch.said = true;
                        lines.push(format!("alerts: {}: {error}", path.display()));
                    }
                }
            }
        }
        self.emit_server_error_events(now, out);
    }

    /// Fold the complete lines of one spool reading.
    fn fold_server_lines(&mut self, lines: &[String], reconcile: bool) {
        for line in lines {
            let Some(record) = server_error::parse_record_line(line) else {
                continue;
            };
            self.fold_server_record(&record, reconcile);
        }
    }

    /// Fold one record into the episode state machine: startup watermark
    /// dedup, quiet-gap episode split, and the per-service/global shape
    /// caps with insertion-time bound enforcement (R4 P1#2/P1#3).
    fn fold_server_record(&mut self, record: &ServerErrorRecord, reconcile: bool) {
        let slug = record.service.slug().to_owned();
        let fingerprint = record.fingerprint.clone();
        let shape = (slug.clone(), fingerprint.clone());

        // Immutable startup overlap watermark: only the first tail read
        // dedups records at or before the newest seeded generation's last
        // time. A fresh monitor has no watermark.
        if reconcile
            && let Some(watermark) = self.server_seed_watermarks.get(&shape)
            && record.at_ms <= *watermark
        {
            return;
        }

        // Resolve the episode this record joins. A shape with an unbroken
        // quiet continuity joins its current episode; a new shape is
        // admitted up to the per-service cap (256) and the global mapping
        // cap (1024), beyond which it routes to the overflow bucket
        // (which itself continues across records).
        let shape_known = self.server_shape_current.contains_key(&shape);
        let mut routed = shape.clone();
        let mut join_key = self.current_continuing_key(&shape, record.at_ms);
        let mut routed_to_overflow = fingerprint == OVERFLOW_FINGERPRINT;
        let per_service_cap_full = fingerprint != OVERFLOW_FINGERPRINT
            && !shape_known
            && self.retained_normal_shape_count(&slug) >= MAX_SHAPES_PER_SERVICE;
        let shape_map_cap_full = fingerprint != OVERFLOW_FINGERPRINT
            && !shape_known
            && self.server_shape_current.len() >= MAX_RETAINED_SHAPE_CURRENT;
        if join_key.is_none() && (per_service_cap_full || shape_map_cap_full) {
            // R3 P1#4: the per-service count is age-independent so an old
            // backlog cannot bypass the 256-shape cap. R4 P1#3 adds the
            // global 1024-mapping ceiling (multiple services / oversized
            // seeds). A shape already mapped keeps its own lineage; only
            // genuinely new shapes are routed here.
            routed = (slug.clone(), OVERFLOW_FINGERPRINT.to_owned());
            join_key = self.current_continuing_key(&routed, record.at_ms);
            routed_to_overflow = true;
        }

        // R4 P1#2: records whose original fingerprint was absorbed into the
        // overflow bucket before the restart (or that already carry the
        // overflow fingerprint) must also reconcile against the seeded
        // OVERFLOW watermark. Without this, replaying the overflow source
        // records grows an open overflow episode (count 44 -> 88) or,
        // after a cleared overflow seed (cleared rows insert no mapping),
        // re-creates every absorbed shape as an individual fresh episode.
        // The timestamp guard preserves genuinely new recurrences whose
        // capture time is after the seeded overflow watermark.
        if reconcile
            && (routed_to_overflow || !shape_known)
            && let Some(overflow_watermark) = self
                .server_seed_watermarks
                .get(&(slug.clone(), OVERFLOW_FINGERPRINT.to_owned()))
            && record.at_ms <= *overflow_watermark
        {
            return;
        }

        let new_mapping = !self.server_shape_current.contains_key(&routed);
        let episode_cap_full = self.server_episodes.len() >= MAX_RETAINED_EPISODES;
        let shape_cap_full =
            new_mapping && self.server_shape_current.len() >= MAX_RETAINED_SHAPE_CURRENT;

        let key = if let Some(key) = join_key {
            key
        } else if episode_cap_full || shape_cap_full {
            // R4 P1#3: enforce the hard bounds at insertion time. The
            // tick-start prune only reclaims terminal episodes and cannot
            // help during a sustained DB write failure where every
            // episode stays Dirty (17 quiet-gap waves of 256 shapes reach
            // 4 352 episodes). Coalesce into a retained episode instead
            // of inserting the 4097th episode or the 1025th mapping.
            match self.coalesce_retained_episode(&routed) {
                Some(key) => key,
                None => self.insert_new_episode(record, &routed),
            }
        } else {
            self.insert_new_episode(record, &routed)
        };

        let Some(episode) = self.server_episodes.get_mut(&key) else {
            return;
        };
        episode.merge(record);
        episode.sync = EpisodeSync::Dirty;
    }

    /// Insert a fresh episode for `routed` and map its shape to the key.
    /// Callers have established that neither hard cap is saturated (or
    /// that no coalesce target exists).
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

    /// Pick a retained episode to merge a bound-pressure record into: the
    /// routed shape's current mapping (its latest episode, including a
    /// quiet-split predecessor), then this service's overflow bucket, then
    /// the newest episode of the same service, and finally — the issue #465
    /// cross-service fallback — the newest retained episode of ANY service
    /// when a brand-new service arrives at global saturation. Returns `None`
    /// only when no episode is retained at all.
    fn coalesce_retained_episode(&self, routed: &(String, String)) -> Option<String> {
        if let Some(key) = self.server_shape_current.get(routed)
            && self.server_episodes.contains_key(key)
        {
            return Some(key.clone());
        }
        let overflow_shape = (routed.0.clone(), OVERFLOW_FINGERPRINT.to_owned());
        if let Some(key) = self.server_shape_current.get(&overflow_shape)
            && self.server_episodes.contains_key(key)
        {
            return Some(key.clone());
        }
        if let Some(key) = self
            .server_episodes
            .iter()
            .filter(|(_, episode)| episode.service.slug() == routed.0.as_str())
            .max_by_key(|(_, episode)| episode.last_at_ms)
            .map(|(key, _)| key.clone())
        {
            return Some(key);
        }
        // Cross-service fallback: keep the global hard cap strict even when
        // the saturated shape belongs to a service with no retained episode.
        self.server_episodes
            .iter()
            .max_by_key(|(_, episode)| episode.last_at_ms)
            .map(|(key, _)| key.clone())
    }

    /// The current episode key for `shape` when its quiet continuity is
    /// unbroken at `record_at_ms`; otherwise `None` (a new episode is due).
    fn current_continuing_key(
        &self,
        shape: &(String, String),
        record_at_ms: i64,
    ) -> Option<String> {
        let key = self.server_shape_current.get(shape)?;
        let episode = self.server_episodes.get(key)?;
        (record_at_ms.saturating_sub(episode.last_at_ms) < self.settings.server_error_quiet_ms)
            .then(|| key.clone())
    }

    /// Count retained normal shapes of `service_slug` currently mapped in
    /// `server_shape_current`. The count is deliberately age-independent:
    /// the admission cap must apply to an old backlog replayed long after
    /// the quiet window too, otherwise aged records bypass the cap and grow
    /// both maps without bound (R3 P1#4). The overflow bucket is excluded.
    fn retained_normal_shape_count(&self, service_slug: &str) -> usize {
        self.server_shape_current
            .keys()
            .filter(|(slug, fingerprint)| {
                slug.as_str() == service_slug && fingerprint != OVERFLOW_FINGERPRINT
            })
            .count()
    }

    /// Reclaim finished server-error state and enforce hard map bounds.
    ///
    /// 1. Episodes whose store row is terminal (not `open`) and whose newest
    ///    record is at least one quiet window old are pruned together with
    ///    their shape mapping. Dirty/pending and open episodes are preserved
    ///    so event retry and quiet-clear derivation never lose state.
    /// 2. If `server_episodes` still exceeds [`MAX_RETAINED_EPISODES`], evict
    ///    the oldest terminal episodes first. Active episodes are never
    ///    evicted; the per-service admission cap bounds their creation.
    /// 3. If `server_shape_current` exceeds [`MAX_RETAINED_SHAPE_CURRENT`],
    ///    drop the oldest terminal-backed mappings (and their now-unreferenced
    ///    terminal episodes).
    fn prune_server_state(&mut self, now: i64) {
        let quiet_ms = self.settings.server_error_quiet_ms;

        // 1) Quiet-window GC of synced, store-terminal episodes. Requiring
        //    Synced plus a non-open store row means every event for the
        //    episode was accepted and no retry can be lost.
        let mut aged_out: Vec<String> = Vec::new();
        for (key, episode) in &self.server_episodes {
            let terminal = self.known.get(key).is_some_and(|row| !row.open());
            let aged = now.saturating_sub(episode.last_at_ms) >= quiet_ms;
            if episode.sync == EpisodeSync::Synced && terminal && aged {
                aged_out.push(key.clone());
            }
        }
        for key in aged_out {
            self.remove_server_episode(&key);
        }

        // 2) Hard episode cap: oldest terminal episodes first.
        while self.server_episodes.len() > MAX_RETAINED_EPISODES {
            let oldest_terminal = self
                .server_episodes
                .iter()
                .filter(|(key, _)| self.known.get(*key).is_some_and(|row| !row.open()))
                .min_by_key(|(key, episode)| (episode.last_at_ms, (*key).clone()))
                .map(|(key, _)| key.clone());
            let Some(key) = oldest_terminal else {
                // Only active/pending episodes remain; the admission cap and
                // the spool size bound these, so stop rather than evict live
                // alert state.
                break;
            };
            self.remove_server_episode(&key);
        }

        // Drop any mapping whose episode is already gone.
        self.server_shape_current
            .retain(|_, key| self.server_episodes.contains_key(key));

        // 3) Hard shape-mapping cap: oldest terminal-backed mappings first.
        while self.server_shape_current.len() > MAX_RETAINED_SHAPE_CURRENT {
            let oldest_shape = self
                .server_shape_current
                .iter()
                .filter(|(_, key)| self.known.get(*key).is_some_and(|row| !row.open()))
                .min_by_key(|((_, fingerprint), key)| {
                    let last_at = self
                        .server_episodes
                        .get(*key)
                        .map_or(0, |episode| episode.last_at_ms);
                    (last_at, fingerprint.clone(), (*key).clone())
                })
                .map(|(shape, _)| shape.clone());
            let Some(shape) = oldest_shape else {
                break;
            };
            if let Some(key) = self.server_shape_current.remove(&shape)
                && self.known.get(&key).is_some_and(|row| !row.open())
            {
                self.server_episodes.remove(&key);
            }
        }
    }

    /// Remove one episode and every shape mapping pointing at its key.
    fn remove_server_episode(&mut self, key: &str) {
        self.server_episodes.remove(key);
        self.server_shape_current
            .retain(|_, mapped_key| mapped_key != key);
    }

    /// Derive one desired event per episode from the store's known rows:
    /// unknown → Fire; open and quiet-due → Clear; open and grown → Update;
    /// non-open rows → nothing (a recurrence is a new episode key).
    fn emit_server_error_events(&mut self, now: i64, out: &mut Vec<Event>) {
        let quiet_ms = self.settings.server_error_quiet_ms;
        let keys: Vec<String> = self.server_episodes.keys().cloned().collect();
        for key in keys {
            let event: Option<Event> = {
                let Some(episode) = self.server_episodes.get(&key) else {
                    continue;
                };
                match self.known.get(&key) {
                    None => Some(Event::Fire {
                        key: key.clone(),
                        kind: KIND,
                        subject: episode.service.slug().to_owned(),
                        evidence: episode.evidence(now),
                        text: episode.alert_text(),
                        notice: false,
                    }),
                    Some(row) if row.open() => {
                        let quiet_due = now.saturating_sub(episode.last_at_ms) >= quiet_ms;
                        let grown = episode.count > row.evidence["count"].as_u64().unwrap_or(0)
                            || episode.last_at_ms
                                > row.evidence["last_at_ms"].as_i64().unwrap_or(0);
                        if quiet_due {
                            Some(Event::Clear {
                                key: key.clone(),
                                evidence: episode.clear_evidence(now, quiet_ms),
                            })
                        } else if grown {
                            Some(Event::Update {
                                key: key.clone(),
                                evidence: episode.evidence(now),
                                text: episode.alert_text(),
                            })
                        } else {
                            None
                        }
                    }
                    Some(_) => None,
                }
            };
            if let Some(event) = event {
                // The desired event is pending until the flush's Ok path
                // calls [`Self::note_server_event_synced`].
                if let Some(episode) = self.server_episodes.get_mut(&key) {
                    episode.sync = EpisodeSync::Dirty;
                }
                out.push(event);
            }
        }
    }

    /// Mark the episode owning `key` as synced after its event was accepted
    /// by the store (`alert_record` returned `Ok`). Called from
    /// [`super::record::Monitor::flush_with`] only on the success path.
    pub(super) fn note_server_event_synced(&mut self, key: &str) {
        if let Some(episode) = self.server_episodes.get_mut(key) {
            episode.sync = EpisodeSync::Synced;
        }
    }

    /// Rebuild the episodes and the immutable seed watermarks from the
    /// `server_error` alert rows the loop starts with (oldest first; one
    /// current row per key). Called from
    /// [`super::start::Monitor::seed_rows`] after every row is in `known`.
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
            let Some(episode) = ServerEpisode::from_evidence(key, evidence) else {
                continue;
            };
            let shape = (
                episode.service.slug().to_owned(),
                episode.fingerprint.clone(),
            );
            let last_at_ms = episode.last_at_ms;
            // R3 P1#3: the watermark must span BOTH evidence blobs. A clear
            // derived from a grown episode (or accepted after delayed
            // updates) can stamp a newer `last_at_ms` into
            // `cleared_evidence` while the row's `evidence` still carries
            // the older Fire/Update payload. Seeding from `evidence` alone
            // would let an old still-spooled record between the two
            // timestamps pass the overlap dedup and re-fire a duplicate
            // episode after restart.
            let cleared_last_at = row
                .get("cleared_evidence")
                .and_then(|cleared| cleared.get("last_at_ms"))
                .and_then(Value::as_i64);
            let watermark = last_at_ms.max(cleared_last_at.unwrap_or(last_at_ms));
            // Every seeded generation — open or cleared — sets the immutable
            // overlap watermark for its shape (take the newest across rows).
            self.server_seed_watermarks
                .entry(shape.clone())
                .and_modify(|existing| *existing = (*existing).max(watermark))
                .or_insert(watermark);
            if row["state"].as_str().unwrap_or("open") == "open" {
                // The seed mirrors the store's authoritative open rows one-for-one
                // (the startup reconciliation must track every open PG alert so it
                // can derive Clear/Update). The hard caps are enforced at insertion
                // for newly folded records (`fold_server_record` ->
                // `coalesce_retained_episode`, including its cross-service
                // fallback) and by `prune_server_state` once rows turn terminal;
                // live open seed episodes are never evicted as if stale.
                self.server_shape_current.insert(shape, key.to_owned());
                self.server_episodes.insert(key.to_owned(), episode);
            }
            // Cleared/judged rows contribute only the watermark: a later
            // recurrence has no current episode and creates a fresh key.
        }
    }
}

// ── R4 Surgical Author Round 4 edge regressions ────────────────────────────
//
// These tests live inline in this production file on purpose: the R4 review
// mandate restricts the commit to `server_errors.rs` and
// `spawn-core/src/server_error.rs`, so the R3 external harness
// (`alerts/tests/server_errors.rs`) stays untouched and its 23 tests keep
// running against the modified production code. The helpers below are
// self-contained mirrors of that harness's TempSpool/Monitor construction.
#[cfg(test)]
mod r4_edge_tests {
    use std::fs;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    use serde_json::{Value, json};
    use spawn_core::server_error::{ServerErrorRecord, Service, Spool};

    use crate::alerts::Settings;
    use crate::alerts::state::{Event, Monitor};

    use super::{
        MAX_RETAINED_EPISODES, MAX_RETAINED_SHAPE_CURRENT, MAX_SHAPES_PER_SERVICE,
        OVERFLOW_FINGERPRINT, SpoolWatch, episode_key, read_spool_appended,
    };

    /// Unique spool path under the process temp directory; removes the
    /// active file, the `.1` rotation generation and the `.lock` sidecar.
    struct R4Spool {
        path: PathBuf,
    }

    impl R4Spool {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos());
            let path = std::env::temp_dir().join(format!(
                "server-error-r4-{tag}-{}-{nanos}.jsonl",
                std::process::id()
            ));
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn backup(&self) -> PathBuf {
            PathBuf::from(format!("{}.1", self.path.display()))
        }

        fn lock(&self) -> PathBuf {
            PathBuf::from(format!("{}.lock", self.path.display()))
        }
    }

    impl Drop for R4Spool {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
            let _ = fs::remove_file(self.backup());
            let _ = fs::remove_file(self.lock());
        }
    }

    /// Canonical alert settings with the server-error spool pointed at
    /// `log`; every other field mirrors `alerts::tests::settings()`
    /// (quiet window 1 800 000 ms).
    fn test_settings(log: Option<PathBuf>) -> Settings {
        Settings {
            check_ms: 30_000,
            undelivered_ms: 300_000,
            admission_ms: 600_000,
            judge_down_ms: 900_000,
            message_taken_ms: 120_000,
            dump_max_age_ms: 7_200_000,
            bundle_max_age_ms: 93_600_000,
            memory_low_mb: 4096,
            memory_ok_mb: 8192,
            load_high_permille: 900,
            load_ok_permille: 750,
            tmpfs_path: PathBuf::from("/tmp"),
            tmpfs_high_mb: 8000,
            tmpfs_ok_mb: 6000,
            disk_root: None,
            disk_low_gb: 0,
            disk_ok_gb: 45,
            quiet_ms: 900_000,
            integrator_down_ms: 300_000,
            controller_behind_ms: 1_800_000,
            mission_idle_ms: 900_000,
            owner_request_ms: 3_600_000,
            unverified_ms: 86_400_000,
            window_ms: 86_400_000,
            test_log: None,
            live_log: None,
            database_ms: 600_000,
            database_floor_mb: 1024,
            database_ratio: 10,
            test_databases: Vec::new(),
            guardrail_ms: 300_000,
            guardrail_raise_ms: 7_200_000,
            guardrail_clear_ms: 3_600_000,
            stuck_idle_dwell_ms: 60_000,
            stuck_quiet_dwell_ms: 180_000,
            task_stalled_ms: 1_200_000,
            revise_stall_ms: 3_600_000,
            reported_stall_ms: 7_800_000,
            server_error_quiet_ms: 1_800_000,
            server_error_log: log,
            host_fault_streak: crate::alerts::settings::DEFAULT_HOST_FAULT_STREAK,
        }
    }

    fn monitor_for(path: &Path) -> Monitor {
        Monitor::with(test_settings(Some(path.to_path_buf())))
    }

    fn record(service: Service, fingerprint: &str, at_ms: i64) -> ServerErrorRecord {
        ServerErrorRecord {
            service,
            route: "/r4".to_owned(),
            status: 500,
            fingerprint: fingerprint.to_owned(),
            summary: format!("r4 {fingerprint} at {at_ms}"),
            at_ms,
            build_sha: None,
        }
    }

    fn write_records(path: &Path, records: &[ServerErrorRecord]) {
        let spool = Spool::new(path.to_path_buf());
        for record in records {
            spool.append(record).unwrap();
        }
    }

    /// One reading pass; the R4 fixtures must never produce loop lines.
    fn read(monitor: &mut Monitor, now: i64) -> Vec<Event> {
        let mut out = Vec::new();
        let mut lines = Vec::new();
        monitor.read_server_errors(now, &mut out, &mut lines);
        assert!(lines.is_empty(), "unexpected loop lines: {lines:?}");
        out
    }

    fn fire_keys(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Fire { key, .. } => Some(key.clone()),
                _ => None,
            })
            .collect()
    }

    fn hex_fp(index: usize) -> String {
        format!("{index:016x}")
    }

    /// One `server_error` alert row in the shape `Monitor::seed_rows` reads.
    fn seed_row(
        key: &str,
        service: &str,
        fingerprint: &str,
        state: &str,
        count: u64,
        last_at_ms: i64,
    ) -> Value {
        json!({
            "key": key,
            "kind": "server_error",
            "subject": service,
            "state": state,
            "fired_event_id": 1,
            "fired_at_ms": 0,
            "evidence": {
                "service": service,
                "fingerprint": fingerprint,
                "count": count,
                "first_at_ms": last_at_ms,
                "last_at_ms": last_at_ms,
                "route": "/r4",
                "status": 500,
                "sample": "r4 seed sample",
                "build_sha": null,
                "reading_ms": last_at_ms,
            },
        })
    }

    /// R4 Fix #1: a cold start whose active path and `<spool>.1` alias the
    /// SAME `(dev, ino)` generation (the rotate-between-opens race, here
    /// reproduced with a hard link) must fold that generation exactly once.
    /// The bounded identity retry gives up after three snapshots and skips
    /// the aliased backup rather than counting `.1` from zero and the active
    /// tail again.
    #[test]
    fn r4_cold_start_identical_inode_backup_is_folded_once() {
        let tmp = R4Spool::new("inode-alias");
        let path = tmp.path().to_path_buf();
        let line = r#"{"service":"serve","route":"/r4","status":500,"fingerprint":"0123456789abcdef","summary":"alias generation","at_ms":1000,"build_sha":null}"#;
        fs::write(&path, format!("{line}\n")).unwrap();
        fs::hard_link(&path, tmp.backup()).unwrap();

        let mut watch = SpoolWatch::new();
        let first = read_spool_appended(&path, &mut watch)
            .unwrap()
            .expect("the aliased generation is read once");
        assert_eq!(
            first.lines.len(),
            1,
            "the aliased .1 must not add a second copy: {first:?}"
        );
        assert!(
            first.lines[0].contains("alias generation"),
            "{}",
            first.lines[0]
        );

        let again = read_spool_appended(&path, &mut watch).unwrap();
        assert!(again.is_none(), "the seated EOF pass is silent: {again:?}");

        let meta = fs::metadata(&path).unwrap();
        assert_eq!(watch.dev, meta.dev());
        assert_eq!(watch.ino, meta.ino());
    }

    /// R4 Fix #2 (cleared-overflow variant): a cleared `overflow` seed row
    /// contributes only the `("serve", "overflow")` watermark. Replayed
    /// records for the 44 shapes that were absorbed into overflow (indices
    /// 256..299, all at 1 000 ms <= the 2 800 000 ms watermark) must be
    /// deduped even though their own shape watermarks do not exist and no
    /// current mappings remain; a brand-new shape stamped AFTER the
    /// overflow watermark still fires as its own episode.
    #[test]
    fn r4_overflow_watermark_dedupes_cleared_sources_and_keeps_new_shape() {
        let tmp = R4Spool::new("ov-wm-cleared");
        let overflow_key = episode_key(Service::SpawnServe, OVERFLOW_FINGERPRINT, 2_800_000);
        let rows = json!([seed_row(
            &overflow_key,
            "serve",
            OVERFLOW_FINGERPRINT,
            "cleared",
            44,
            2_800_000
        )]);
        let mut monitor = monitor_for(tmp.path());
        monitor.seed_rows(&rows);
        assert_eq!(
            monitor.server_seed_watermarks[&("serve".to_owned(), OVERFLOW_FINGERPRINT.to_owned())],
            2_800_000
        );
        assert!(!monitor.server_episodes.contains_key(&overflow_key));

        let mut records = Vec::new();
        for index in 256..300usize {
            records.push(record(Service::SpawnServe, &hex_fp(index), 1_000));
        }
        let new_fp = "0000000000009999";
        let new_at = 3_000_000;
        records.push(record(Service::SpawnServe, new_fp, new_at));
        write_records(tmp.path(), &records);

        let events = read(&mut monitor, new_at);
        let new_key = episode_key(Service::SpawnServe, new_fp, new_at);
        assert_eq!(fire_keys(&events), vec![new_key.clone()], "{events:?}");
        assert_eq!(monitor.server_episodes.len(), 1);
        assert_eq!(monitor.server_shape_current.len(), 1);
        assert!(monitor.server_episodes.contains_key(&new_key));
        assert!(
            !monitor
                .server_shape_current
                .contains_key(&("serve".to_owned(), OVERFLOW_FINGERPRINT.to_owned())),
            "a cleared overflow seed inserts no mapping"
        );
        for index in 256..300usize {
            assert!(
                !monitor.server_episodes.contains_key(&episode_key(
                    Service::SpawnServe,
                    &hex_fp(index),
                    1_000
                )),
                "overflow source shape {index} must not be re-created"
            );
        }
    }

    /// R4 Fix #2 (open-overflow variant): 256 open normal seed rows plus one
    /// open overflow row carrying count 44. Replaying the 256 admitted
    /// shapes and the 44 overflow-source shapes at the seeded timestamp must
    /// reconcile EVERYTHING away: the overflow bucket stays at count 44 and
    /// the maps stay at 257 entries (the R3 code grew 44 -> 88 and added
    /// 44 source episodes because the overflow watermark was never checked
    /// on the routed replay path).
    #[test]
    fn r4_open_overflow_seed_replay_does_not_grow_bucket() {
        let tmp = R4Spool::new("ov-wm-open");
        let mut rows = Vec::new();
        for index in 0..MAX_SHAPES_PER_SERVICE {
            let fingerprint = hex_fp(index);
            let key = episode_key(Service::SpawnServe, &fingerprint, 1_000);
            rows.push(seed_row(&key, "serve", &fingerprint, "open", 1, 1_000));
        }
        let overflow_key = episode_key(Service::SpawnServe, OVERFLOW_FINGERPRINT, 1_000);
        rows.push(seed_row(
            &overflow_key,
            "serve",
            OVERFLOW_FINGERPRINT,
            "open",
            44,
            1_000,
        ));
        let mut monitor = monitor_for(tmp.path());
        monitor.seed_rows(&Value::Array(rows));
        assert_eq!(monitor.server_episodes.len(), MAX_SHAPES_PER_SERVICE + 1);
        assert_eq!(
            monitor.server_shape_current.len(),
            MAX_SHAPES_PER_SERVICE + 1
        );

        let records: Vec<ServerErrorRecord> = (0..300usize)
            .map(|index| record(Service::SpawnServe, &hex_fp(index), 1_000))
            .collect();
        write_records(tmp.path(), &records);

        let events = read(&mut monitor, 1_000);
        assert!(
            events.is_empty(),
            "every replay record reconciles away: {events:?}"
        );
        assert_eq!(monitor.server_episodes.len(), MAX_SHAPES_PER_SERVICE + 1);
        assert_eq!(
            monitor.server_shape_current.len(),
            MAX_SHAPES_PER_SERVICE + 1
        );
        assert_eq!(monitor.server_episodes[&overflow_key].count, 44);
        for index in MAX_SHAPES_PER_SERVICE..300usize {
            assert!(
                !monitor.server_episodes.contains_key(&episode_key(
                    Service::SpawnServe,
                    &hex_fp(index),
                    1_000
                )),
                "replayed overflow source {index} must not insert an episode"
            );
        }
    }

    /// R4 Fix #3 (episode cap): 256 shapes x 16 quiet-gap waves = 4 096 open
    /// seeded episodes (the exact `MAX_RETAINED_EPISODES` ceiling; the shape
    /// map holds only the 256 newest-wave keys). A 17th wave record for
    /// shape 0 crosses the quiet split AND the episode cap; insertion-time
    /// enforcement must coalesce it into the shape's retained newest episode
    /// (wave 15) instead of inserting the 4 097th episode. The coalesced
    /// episode grows count 1 -> 2 and its last time advances; the read
    /// derives exactly one Update (older waves derive quiet Clears).
    #[test]
    #[allow(clippy::too_many_lines)] // 4096-row seed matrix plus cap/coalesce assertions
    fn r4_episode_cap_coalesces_quiet_wave_instead_of_4097th() {
        let tmp = R4Spool::new("ep-cap");
        let mut rows = Vec::with_capacity(MAX_SHAPES_PER_SERVICE * 16);
        for shape_index in 0..MAX_SHAPES_PER_SERVICE {
            let fingerprint = hex_fp(shape_index);
            for wave in 0..16_i64 {
                let first_at = 1_000 + wave * 2_000_000;
                let key = episode_key(Service::SpawnServe, &fingerprint, first_at);
                rows.push(seed_row(&key, "serve", &fingerprint, "open", 1, first_at));
            }
        }
        let mut monitor = monitor_for(tmp.path());
        monitor.seed_rows(&Value::Array(rows));
        assert_eq!(monitor.server_episodes.len(), MAX_RETAINED_EPISODES);
        assert_eq!(monitor.server_shape_current.len(), MAX_SHAPES_PER_SERVICE);

        let newest_wave_at = 1_000 + 15 * 2_000_000; // 30_001_000
        let coalesced_key = episode_key(Service::SpawnServe, &hex_fp(0), newest_wave_at);
        assert_eq!(
            monitor.server_shape_current[&("serve".to_owned(), hex_fp(0))],
            coalesced_key
        );

        let next_at = 1_000 + 16 * 2_000_000; // 32_001_000
        write_records(
            tmp.path(),
            &[record(Service::SpawnServe, &hex_fp(0), next_at)],
        );
        // Reading clock 999 s after the wave-15 stamp keeps the coalesced
        // episode inside the quiet window for event derivation (its merged
        // last time is `next_at`, so the age saturates to zero).
        let events = read(&mut monitor, newest_wave_at + 999_000);

        assert_eq!(monitor.server_episodes.len(), MAX_RETAINED_EPISODES);
        assert_eq!(monitor.server_shape_current.len(), MAX_SHAPES_PER_SERVICE);
        let coalesced = &monitor.server_episodes[&coalesced_key];
        assert_eq!(coalesced.count, 2, "wave-16 record merges into wave 15");
        assert_eq!(coalesced.last_at_ms, next_at);
        let would_be_key = episode_key(Service::SpawnServe, &hex_fp(0), next_at);
        assert!(
            !monitor.server_episodes.contains_key(&would_be_key),
            "the 4097th episode must never be inserted"
        );

        let updates: Vec<&Event> = events
            .iter()
            .filter(|event| matches!(event, Event::Update { .. }))
            .collect();
        assert_eq!(
            updates.len(),
            1,
            "only the coalesced episode updates: {events:?}"
        );
        assert!(
            matches!(&updates[0], Event::Update { key, evidence, .. }
                if key == &coalesced_key
                    && evidence["count"] == 2
                    && evidence["last_at_ms"] == next_at),
            "{events:?}"
        );
    }

    /// R4 Fix #3 (global shape-map cap): 1 024 distinct open seeded mappings
    /// (768 serve + 256 node-gateway) saturate `MAX_RETAINED_SHAPE_CURRENT`.
    /// A new serve shape is first rejected by the 256/service admission cap
    /// and routed to the serve overflow bucket, but the overflow mapping is
    /// itself new and the map cap is full, so insertion-time coalescing
    /// merges the record into a retained same-service episode. Neither map
    /// grows past 1 024, no `("serve", "overflow")` mapping appears, and no
    /// episode carries the new fingerprint; exactly one episode (the merge
    /// target) has count 2 / last 2 000 and emits the sole Update.
    #[test]
    fn r4_shape_map_cap_coalesces_new_mapping_at_1024() {
        let tmp = R4Spool::new("shape-cap");
        let mut rows = Vec::new();
        for index in 0..768usize {
            let fingerprint = hex_fp(index);
            let key = episode_key(Service::SpawnServe, &fingerprint, 1_000);
            rows.push(seed_row(&key, "serve", &fingerprint, "open", 1, 1_000));
        }
        for index in 0..256usize {
            let fingerprint = hex_fp(index);
            let key = episode_key(Service::SpawnNodeGateway, &fingerprint, 1_000);
            rows.push(seed_row(
                &key,
                "node-gateway",
                &fingerprint,
                "open",
                1,
                1_000,
            ));
        }
        let mut monitor = monitor_for(tmp.path());
        monitor.seed_rows(&Value::Array(rows));
        assert_eq!(monitor.server_episodes.len(), MAX_RETAINED_SHAPE_CURRENT);
        assert_eq!(
            monitor.server_shape_current.len(),
            MAX_RETAINED_SHAPE_CURRENT
        );

        let new_fp = "ffffffffff000001";
        write_records(tmp.path(), &[record(Service::SpawnServe, new_fp, 2_000)]);
        let events = read(&mut monitor, 2_000);

        assert_eq!(monitor.server_episodes.len(), MAX_RETAINED_SHAPE_CURRENT);
        assert_eq!(
            monitor.server_shape_current.len(),
            MAX_RETAINED_SHAPE_CURRENT
        );
        assert!(
            !monitor
                .server_shape_current
                .contains_key(&("serve".to_owned(), OVERFLOW_FINGERPRINT.to_owned())),
            "the overflow mapping must not be inserted at the map cap"
        );
        assert!(
            !monitor
                .server_episodes
                .values()
                .any(|episode| episode.fingerprint == new_fp),
            "the new fingerprint must not get its own episode"
        );

        let grown: Vec<_> = monitor
            .server_episodes
            .values()
            .filter(|episode| episode.count == 2)
            .collect();
        assert_eq!(
            grown.len(),
            1,
            "exactly one coalesce target grew: {events:?}"
        );
        let target = grown[0];
        assert_eq!(target.last_at_ms, 2_000);
        assert_eq!(target.service, Service::SpawnServe);
        assert_ne!(target.fingerprint, OVERFLOW_FINGERPRINT);
        assert!(
            target.fingerprint.starts_with("0000000000000"),
            "coalesce target is one of the 768 seeded serve shapes: {}",
            target.fingerprint
        );

        assert_eq!(
            events.len(),
            1,
            "the coalesced target emits one Update: {events:?}"
        );
        assert!(
            matches!(&events[0], Event::Update { key, evidence, .. }
                if key == &target.key
                    && evidence["count"] == 2
                    && evidence["last_at_ms"] == 2_000),
            "{events:?}"
        );
    }

    /// Issue #465 replay class 1: a non-`NotFound` open failure on the cold
    /// `<spool>.1` rotation backup (here `EACCES` from a `000` mode, which a
    /// non-root test user hits exactly as a manually mismatched permission)
    /// must be a NON-FATAL warning. The active spool's records are still
    /// ingested and fire their episode; the pass returns `Ok` with a
    /// `rotation backup … unreadable` line instead of propagating the error
    /// and blocking active ingestion.
    #[test]
    fn r5_unreadable_cold_backup_warns_but_active_spool_still_ingests() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = R4Spool::new("backup-eacces");
        write_records(
            tmp.path(),
            &[record(Service::SpawnServe, "cold-backup-ok", 1_000)],
        );
        let backup = tmp.backup();
        fs::write(&backup, b"{\"kind\":\"server_error\"}\n").unwrap();
        fs::set_permissions(&backup, fs::Permissions::from_mode(0o000)).unwrap();
        // Root / CAP_DAC_OVERRIDE bypasses the mode bit: skip the EACCES
        // witness rather than assert a condition the privilege makes false.
        if fs::File::open(&backup).is_ok() {
            let _ = fs::set_permissions(&backup, fs::Permissions::from_mode(0o644));
            return;
        }

        let mut monitor = monitor_for(tmp.path());
        let mut out = Vec::new();
        let mut lines = Vec::new();
        monitor.read_server_errors(1_000, &mut out, &mut lines);

        let expected_key = episode_key(Service::SpawnServe, "cold-backup-ok", 1_000);
        assert!(
            fire_keys(&out).contains(&expected_key),
            "the active spool record must still fire despite the unreadable .1: {out:?}"
        );
        let warning = lines
            .iter()
            .find(|line| line.contains("rotation backup") && line.contains("unreadable"))
            .unwrap_or_else(|| panic!("expected a non-fatal .1 warning in loop lines: {lines:?}"));
        assert!(
            warning.contains("Permission denied"),
            "the warning should carry the underlying open error: {warning}"
        );
        // Restore so the temp-dir drop can remove the sidecar cleanly.
        let _ = fs::set_permissions(&backup, fs::Permissions::from_mode(0o644));
    }

    /// Issue #465 replay class 2 (extreme cap saturation at STARTUP):
    /// PostgreSQL already holds more than [`MAX_RETAINED_EPISODES`] open
    /// `server_error` rows — 256 shapes x 17 quiet waves = 4 352 rows. The
    /// startup seed mirrors the store's authoritative open rows one-for-one
    /// (so every open PG alert stays trackable for Clear/Update); the hard cap
    /// is enforced when a NEW record folds at saturation: it coalesces into a
    /// retained target and never creates a 4 353rd episode, emitting exactly
    /// one bounded Update. This is the R6 extreme-saturation replay witness.
    #[test]
    fn r5_seed_over_4096_open_rows_mirrors_and_fold_coalesces() {
        let tmp = R4Spool::new("seed-over-cap");
        let mut rows = Vec::with_capacity(MAX_SHAPES_PER_SERVICE * 17);
        for shape_index in 0..MAX_SHAPES_PER_SERVICE {
            let fingerprint = hex_fp(shape_index);
            for wave in 0..17_i64 {
                let first_at = 1_000 + wave * 2_000_000;
                let key = episode_key(Service::SpawnServe, &fingerprint, first_at);
                rows.push(seed_row(&key, "serve", &fingerprint, "open", 1, first_at));
            }
        }
        let seeded = rows.len();
        assert!(seeded > MAX_RETAINED_EPISODES);
        let mut monitor = monitor_for(tmp.path());
        monitor.seed_rows(&Value::Array(rows));

        // The seed mirrors every authoritative open row; each shape's repeated
        // quiet waves share one current shape mapping (the newest wave key).
        assert_eq!(monitor.server_episodes.len(), seeded);
        assert_eq!(monitor.server_shape_current.len(), MAX_SHAPES_PER_SERVICE);

        // A fresh post-restart record at saturation routes to a retained
        // coalesce target and never inserts another episode.
        let next_at = 1_000 + 17 * 2_000_000; // 34_001_000
        write_records(
            tmp.path(),
            &[record(Service::SpawnServe, "post-seed-new-fp", next_at)],
        );
        let events = read(&mut monitor, next_at);

        assert_eq!(monitor.server_episodes.len(), seeded, "no 4353rd episode");
        assert!(monitor.server_shape_current.len() <= MAX_RETAINED_SHAPE_CURRENT);
        let updates: Vec<&Event> = events
            .iter()
            .filter(|event| matches!(event, Event::Update { .. }))
            .collect();
        assert_eq!(
            updates.len(),
            1,
            "the saturated replay coalesces to one Update: {events:?}"
        );
    }

    /// Issue #465 `coalesce_retained_episode` cross-service fallback: when a
    /// bound-pressure record belongs to a service with NO retained episode
    /// (a brand-new service at global saturation), the target selection falls
    /// back to the newest retained episode of ANY service instead of inserting
    /// past the global hard cap.
    #[test]
    fn r5_coalesce_cross_service_fallback_picks_any_retained_episode() {
        let tmp = R4Spool::new("cross-svc-coalesce");
        let mut rows = Vec::new();
        for index in 0..2usize {
            let fingerprint = format!("{index:016x}");
            let key = episode_key(Service::SpawnNodeGateway, &fingerprint, 1_000);
            rows.push(seed_row(
                &key,
                "node-gateway",
                &fingerprint,
                "open",
                1,
                1_000,
            ));
        }
        let mut monitor = monitor_for(tmp.path());
        monitor.seed_rows(&Value::Array(rows));
        assert_eq!(monitor.server_episodes.len(), 2);

        let target = monitor
            .coalesce_retained_episode(&("serve".to_owned(), "brand-new-serve-fp".to_owned()))
            .expect("a retained cross-service target exists");
        let episode = &monitor.server_episodes[&target];
        assert_eq!(
            episode.service,
            Service::SpawnNodeGateway,
            "the fallback picks a retained episode of another service: {target}"
        );
    }
}
