//! `spawn backup restore-drill --only controllers` (objective 198): each
//! live controller is its own commit's tree.
//!
//! A controller is the tree a mission's live system runs from (the gate,
//! its scenarios, the backlog, the maintenance script): `git archive` of
//! one commit of the mission's source, built by deploy/controller.sh as
//! `$SPAWN_LIVE/controllers/<name>-<commit>`; a same-commit rebuild with a
//! different packaged gate publishes the gap-free generation
//! `<name>-<commit>-<gate8>` (first 8 hex of the gate's SHA-256), with a
//! `.g<N>` collision fallback, leaving the previous tree intact. The
//! symlinks `<name>` (current) and `<name>.prev` (the one before it) point
//! at the active generation; every built tree carries a `.controller` file
//! naming its full 40-hex commit.
//!
//! Which controllers: each open or active mission whose gate lies under
//! `$SPAWN_LIVE/controllers/<name>/` (`SPAWN_LIVE`, else
//! `~/.local/share/spawn-rsi`) names controller `<name>`, and its first
//! source is the live repository the controller was built from. A mission
//! with no gate, a gate elsewhere, under `<name>.prev` (the previous
//! controller) or under a built tree (`<name>-<commit>` or a
//! `<name>-<commit>-<gate8>[.g<N>]` generation, a real directory rather
//! than the `<name>` link) is skipped and named. Missions that share a
//! controller but name different sources fail it.
//!
//! LIVE, per controller, its current tree and its previous one (when its
//! link is there): the live directory, held open while it is read (so a
//! switch keeps it: deploy/controller.sh's /proc rule), equals `git archive`
//! of the commit its `.controller` names, from the live source, extracted
//! into the drill's scratch directory. Left out ([`LEFT_OUT`]): what
//! deploy/controller.sh adds and git does not hold. Every file and symlink
//! is compared by path: a file's executable bit and sha256, a symlink's
//! target; a path on one side only, or a file on one side and a symlink on
//! the other, differs. Directories are not entries. Nothing live is
//! written.
//!
//! HELD (objective 199), per controller, its current tree and its previous
//! one: the sources are first restored from the newest bundle chain, as
//! `--only missions` restores them (decrypted in a pipe, the manifest and
//! `repos/*` alone, never a transcript: [`super::restore_sources`]). X is
//! the first commit of `git rev-list --topo-order <commit>` in the live
//! source that the restored mirror holds (reachable from its refs); `git
//! archive X` from the mirror equals `git archive X` from the live source,
//! both extracted into scratch and compared as LIVE compares. The lag from
//! X to the tree's commit (`lag_commits`: `X..commit`; `lag_hours`: whole
//! hours by committer time) is recorded, never a failure: deploys are
//! several a day and bundles one. What HELD proves: the same commit id pins
//! the same tree, and objects that pass `fsck --full` give the same
//! archive, so it adds that X extracts whole from the off-site copy into a
//! usable tree. A tree fails also when its HELD trees differ, or when the
//! mirror holds no commit of its history (its `held` null).
//!
//! One `backup.drilled.controllers` per controller (see [`record`]), naming
//! the bundle; exit 0 only when every controller passed, 1 when one failed
//! or no mission names a controller, 2 when the drill cannot run or a
//! record is refused. A run that cannot restore the backup records one
//! failed record of the drill record's fields alone (its reason "the backup
//! cannot be restored: ...") and exits 1.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::{
    Bundle, DrillDir, Mirrors, NAMED, REASON_CHARS, elapsed_ms, git, restore_sources, run_git,
};
use crate::backup::{Settings, sha256_file};

/// The three generated gate slots `deploy/controller.sh build` installs
/// under a controller's `bin/`: the host-native legacy slot
/// `bin/spawn-gate` (the fifth build argument, kept for older callers and
/// host-native deploys) and the two pinned per-architecture slots
/// `bin/spawn-gate-linux-x86_64` / `bin/spawn-gate-linux-aarch64` that the
/// multi-arch controller generation carries. Every slot is a generated
/// artifact git does not hold.
pub(super) const GATE_SLOTS: [&str; 3] = [
    "bin/spawn-gate",
    "bin/spawn-gate-linux-x86_64",
    "bin/spawn-gate-linux-aarch64",
];

/// What deploy/controller.sh adds to a controller and git does not hold:
/// never compared (a directory's whole subtree). The three [`GATE_SLOTS`]
/// are the generated gate binaries installed by `controller.sh build`;
/// [`entries`] only skips each one when it is the regular non-symlink file
/// with an execute bit that the installer creates (`install -m 0755`), so a
/// non-executable regular file, a symlink, another special entry or a
/// directory at any gate-slot path is still compared and reported as drift
/// (Codex R3 P2a; the earlier R2 rule only excluded non-regular entries; the
/// multi-arch gate change generalized the rule from the legacy slot to all
/// three slots). The array order is serialized into drill records'
/// `left_out` JSON and pinned by `rsi/scenarios/nightly/198.sh`.
/// `.controller-slots` (#585) uses the regular-file check without an exec bit.
pub(super) const LEFT_OUT: [&str; 7] = [
    ".controller",
    ".deps",
    ".controller-slots",
    "web/node_modules",
    "bin/spawn-gate",
    "bin/spawn-gate-linux-x86_64",
    "bin/spawn-gate-linux-aarch64",
];

/// `--only`'s value for this drill.
pub(super) const CONTROLLERS: &str = "controllers";

/// The record's type.
const TYPE: &str = "backup.drilled.controllers";

/// One entry of a tree: a file (its executable bit and sha256), a symlink
/// (its target) or anything else (a fifo, a socket: never equal).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
    File { executable: bool, sha256: String },
    Link(PathBuf),
    Other,
}

/// A controller its missions name.
#[derive(Debug, Default)]
struct Named {
    missions: Vec<i64>,
    sources: BTreeSet<String>,
}

/// Where a mission's gate lies.
#[derive(Debug, PartialEq, Eq)]
enum Gate {
    /// Under the current link of this controller.
    Controller(String),
    /// Not a controller's: why.
    Skipped(String),
}

/// Stable failure categories for a controllers drill leg (PR #523). The
/// routed `drill_failed` alert carries the token in `failure_category` so
/// the 2026-12-03 class of red (a stamped commit absent from the stale source
/// repo, rc128 "not a tree object") is triaged by category instead of being
/// lumped into a generic tree mismatch. The SQL wire contract bounds the
/// record/tree `category` strings to at most 64 characters.
const CATEGORY_SOURCE_MISSING_COMMIT: &str = "source_missing_commit";
const CATEGORY_SOURCE_REPO_UNREADABLE: &str = "source_repo_unreadable";
const CATEGORY_TREE_MISMATCH: &str = "tree_mismatch";
const CATEGORY_CONTROLLER_UNREADABLE: &str = "controller_unreadable";
const CATEGORY_CONTROLLER_STAMP_INVALID: &str = "controller_stamp_invalid";
const CATEGORY_SOURCE_CONFIGURATION: &str = "source_configuration";
const CATEGORY_HELD_COVERAGE_FAILED: &str = "held_coverage_failed";
const CATEGORY_HELD_TREE_MISMATCH: &str = "held_tree_mismatch";
/// The controller-less run record when the backup chain itself cannot be
/// restored (`restore_sources` failed).
const CATEGORY_BACKUP_RESTORE_UNAVAILABLE: &str = "backup_restore_unavailable";

/// The four diff facets behind a tree comparison. They are counters, not a
/// partition: a path whose bytes and mode both differ adds to both
/// `changed_bytes` and `mode_or_symlink`. The old record reported only
/// `differing.len()` against `live.files`, where the difference set is the
/// union of both sides and `files` is the live count — an archive-only path
/// made the ratio look like "N of M live paths".
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct DiffCounts {
    /// Paths present only on the live side.
    live_only: usize,
    /// Paths present only in the archived commit tree.
    archive_only: usize,
    /// File paths whose sha256 differs.
    changed_bytes: usize,
    /// Paths whose executable bit, mode/kind or symlink target differs.
    mode_or_symlink: usize,
}

impl DiffCounts {
    fn json(&self) -> Value {
        json!({
            "live_only": self.live_only,
            "archive_only": self.archive_only,
            "changed_bytes": self.changed_bytes,
            "mode_or_symlink": self.mode_or_symlink,
        })
    }
}

/// A comparison's named difference lines (path order) plus the facet counts.
#[derive(Debug, Default)]
struct DiffReport {
    lines: Vec<String>,
    counts: DiffCounts,
}

/// One tree drilled (current or previous).
struct Tree {
    commit: String,
    files: usize,
    differing: Vec<String>,
    /// Stable category of the LIVE leg's failure, when it failed to compare
    /// or found differences; None when the LIVE leg passed clean.
    category: Option<&'static str>,
    /// Why it could not be compared, when it could not (persisted in the
    /// serialized Tree; the old `json()` dropped it).
    error: Option<String>,
    /// The four facets of the LIVE comparison.
    counts: DiffCounts,
    /// HELD: the newest commit of its history the backup holds, compared.
    held: Option<Held>,
    /// Why HELD failed (no commit held, a mirror that cannot be read), when
    /// it did.
    held_error: Option<String>,
}

/// HELD for one tree (objective 199).
struct Held {
    commit: String,
    lag_commits: u64,
    lag_hours: i64,
    files: usize,
    differing: Vec<String>,
    counts: DiffCounts,
}

impl Tree {
    /// LIVE alone.
    fn live_ok(&self) -> bool {
        self.error.is_none() && self.differing.is_empty()
    }

    /// A LIVE leg that could not be compared at all (a missing commit
    /// object, an unreadable source or controller, a bad stamp).
    fn unread(commit: &str, category: &'static str, error: &str) -> Self {
        Self {
            commit: commit.to_string(),
            files: 0,
            differing: Vec::new(),
            category: Some(category),
            error: Some(cap_error(error)),
            counts: DiffCounts::default(),
            held: None,
            held_error: None,
        }
    }

    /// A LIVE comparison that ran and found differences.
    fn mismatched(commit: String, files: usize, report: DiffReport) -> Self {
        Self {
            commit,
            files,
            differing: report.lines,
            category: Some(CATEGORY_TREE_MISMATCH),
            error: None,
            counts: report.counts,
            held: None,
            held_error: None,
        }
    }

    /// A LIVE comparison that ran and matched the commit's tree.
    fn matched(commit: String, files: usize, counts: DiffCounts) -> Self {
        Self {
            commit,
            files,
            differing: Vec::new(),
            category: None,
            error: None,
            counts,
            held: None,
            held_error: None,
        }
    }

    fn mismatches(&self) -> usize {
        self.differing.len() + self.held.as_ref().map_or(0, |held| held.differing.len())
    }

    /// The category the record's top-level `failure_category` carries for
    /// this tree: the LIVE leg first (its archive/classification or its
    /// mismatch), then the HELD leg. `None` when the whole tree passed.
    fn primary_category(&self) -> Option<&'static str> {
        if let Some(category) = self.category {
            return Some(category);
        }
        if self.held_error.is_some() {
            return Some(CATEGORY_HELD_COVERAGE_FAILED);
        }
        if self
            .held
            .as_ref()
            .is_some_and(|held| !held.differing.is_empty())
        {
            return Some(CATEGORY_HELD_TREE_MISMATCH);
        }
        None
    }

    fn json(&self) -> Value {
        let held = self.held.as_ref().map_or(Value::Null, |held| {
            json!({
                "commit": held.commit,
                "lag_commits": held.lag_commits,
                "lag_hours": held.lag_hours,
                "ok": self.held_error.is_none() && held.differing.is_empty(),
                "files": held.files,
                "differing": held.differing.iter().take(NAMED).collect::<Vec<_>>(),
                "counts": held.counts.json(),
            })
        });
        json!({
            "commit": self.commit,
            "category": self.category,
            "error": self.error,
            "held_error": self.held_error,
            "live": {
                "ok": self.live_ok(),
                "files": self.files,
                "differing": self.differing.iter().take(NAMED).collect::<Vec<_>>(),
                "counts": self.counts.json(),
            },
            "held": held,
        })
    }

    /// Why it failed, for the record's reason; None when it passed. The
    /// category tag and the four facet counts make the reason self-describing
    /// for the routed alert and the nightly logs.
    fn why(&self, which: &str) -> Option<String> {
        let mut why = Vec::new();
        if let Some(error) = &self.error {
            let category = self.category.unwrap_or("unclassified");
            why.push(format!("{which} [{category}]: {error}"));
        }
        if !self.differing.is_empty() {
            why.push(format!(
                "{which} {} [{CATEGORY_TREE_MISMATCH}]: {} path(s) differ — live-only {}, \
                 archive-only {}, changed bytes {}, mode/symlink {}; the first: {}",
                short(&self.commit),
                self.differing.len(),
                self.counts.live_only,
                self.counts.archive_only,
                self.counts.changed_bytes,
                self.counts.mode_or_symlink,
                self.differing.first().map_or("", String::as_str),
            ));
        }
        if let Some(error) = &self.held_error {
            why.push(format!(
                "{which} {} [{CATEGORY_HELD_COVERAGE_FAILED}]: {error}",
                short(&self.commit)
            ));
        } else if let Some(held) = &self.held
            && !held.differing.is_empty()
        {
            why.push(format!(
                "{which} {} [{CATEGORY_HELD_TREE_MISMATCH}]: held {}: {} path(s) differ \
                 between git archive from the backup's mirror and from the live source — \
                 live-only {}, archive-only {}, changed bytes {}, mode/symlink {}; the first: {}",
                short(&self.commit),
                short(&held.commit),
                held.differing.len(),
                held.counts.live_only,
                held.counts.archive_only,
                held.counts.changed_bytes,
                held.counts.mode_or_symlink,
                held.differing.first().map_or("", String::as_str),
            ));
        }
        (!why.is_empty()).then(|| why.join("; "))
    }

    /// HELD said for the console.
    fn held_said(&self) -> String {
        match &self.held {
            Some(held) => format!(
                " (held {}, lag {} commit(s), {} h)",
                short(&held.commit),
                held.lag_commits,
                held.lag_hours
            ),
            None => " (held: none)".to_string(),
        }
    }
}

/// Keep a persisted tree error within the SQL wire contract's 1000-character
/// bound for `error` / `held_error` (the strict `spawn_backup_record` shape
/// check rejects longer strings).
fn cap_error(text: &str) -> String {
    text.chars().take(1000).collect()
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// The drill: `parent` is the scratch directory's resolved parent, `live`
/// is `$SPAWN_LIVE`.
pub(super) fn drill(
    store: &PostgresStore,
    settings: &Settings,
    parent: &Path,
    live: &Path,
) -> Result<i32, String> {
    println!(
        "restore-drill: --only controllers: each controller an open or active mission's gate \
         names, current and previous, compared with git archive of its commit from the live \
         source; read only ({} left out); and the newest commit of its history the newest \
         bundle chain holds, restored (manifest.json and repos/* alone, decrypted in a pipe), \
         compared with the live source's",
        LEFT_OUT.join(", ")
    );
    let started = Instant::now();
    let run = store.now_ms().map_err(|error| error.to_string())?;
    let listed = store
        .alert_mission_gates()
        .map_err(|error| format!("the missions' gates: {error}"))?;
    let controllers = live.join("controllers");
    let named = named_controllers(&listed, &controllers);
    if named.is_empty() {
        println!(
            "restore-drill: FAILED: no open or active mission's gate names a controller under {}",
            controllers.display()
        );
        return Ok(1);
    }
    let scratch = DrillDir::create(parent)?;
    let sources: BTreeSet<String> = named
        .values()
        .filter(|named| named.sources.len() == 1)
        .flat_map(|named| named.sources.iter().cloned())
        .filter(|source| !source.is_empty())
        .collect();
    let (bundle, mirrors) = match restore_sources(store, settings, &sources, scratch.path()) {
        Ok(restored) => restored,
        Err((bundle, reason)) => {
            let reason = format!("the backup cannot be restored: {reason}");
            println!("restore-drill: FAILED: {reason}");
            scratch.remove()?;
            let record = json!({
                "type": TYPE,
                "ok": false,
                "reason": reason.chars().take(REASON_CHARS).collect::<String>(),
                "bundle": bundle.key,
                "bundle_event_id": bundle.event_id,
                "mismatches": 0,
                "duration_ms": elapsed_ms(started),
                // R3: the run start orders overlapping runs in the alert
                // fold's `after` run guard; the controller-less run record
                // carries it like every per-controller record does.
                "run": run,
                // PR #523: the alert router classifies this controller-less
                // run record as subject `controllers`; name the class.
                "failure_category": CATEGORY_BACKUP_RESTORE_UNAVAILABLE,
            });
            if let Err(error) = store.backup_record(&record) {
                eprintln!("spawn backup restore-drill: {TYPE} was not recorded: {error}");
                return Ok(2);
            }
            return Ok(1);
        }
    };
    println!(
        "restore-drill: --only controllers: restored {} source(s) from the bundle {} (record {})",
        sources.len(),
        bundle.key,
        bundle.event_id
    );
    let mut records = Vec::new();
    for (name, named) in &named {
        let drilled = Drilled {
            controllers: &controllers,
            scratch: scratch.path(),
            mirrors: &mirrors,
            bundle: &bundle,
            run,
            started,
        };
        let (record, said) = drill_one(&drilled, name, named);
        let ok = record["ok"].as_bool() == Some(true);
        if ok {
            println!("controllers: {name}: passed: {said}");
        } else {
            println!(
                "controllers: {name}: FAILED: {}",
                record["reason"].as_str().unwrap_or_default()
            );
        }
        records.push(record);
    }
    scratch.remove()?;
    let passed = records
        .iter()
        .filter(|record| record["ok"].as_bool() == Some(true))
        .count();
    let mut code = i32::from(passed != records.len());
    for record in &records {
        if let Err(error) = store.backup_record(record) {
            eprintln!(
                "spawn backup restore-drill: {TYPE} of {} was not recorded: {error}",
                record["controller"].as_str().unwrap_or_default()
            );
            code = 2;
        }
    }
    println!(
        "restore-drill: --only controllers: {passed} of {} controllers are their commits' trees",
        records.len()
    );
    Ok(code)
}

/// The controllers the missions' gates name (said: each mission skipped),
/// by name.
fn named_controllers(listed: &Value, controllers: &Path) -> BTreeMap<String, Named> {
    let resolved = controllers.canonicalize().ok();
    let mut named: BTreeMap<String, Named> = BTreeMap::new();
    for mission in listed.as_array().into_iter().flatten() {
        let id = mission["mission"].as_i64().unwrap_or_default();
        let Some(gate) = mission["gate"].as_str() else {
            println!("controllers: skipped mission {id}: it has no gate");
            continue;
        };
        match gate_of(Path::new(gate), controllers, resolved.as_deref()) {
            Gate::Controller(name) => {
                let entry = named.entry(name).or_default();
                entry.missions.push(id);
                entry
                    .sources
                    .insert(mission["source"].as_str().unwrap_or_default().to_string());
            }
            Gate::Skipped(why) => println!("controllers: skipped mission {id}: {why}"),
        }
    }
    named
}

/// Which controller a gate names: the first component under
/// `controllers` (as given, or resolved) when that is a controller's
/// current link (or a name whose link is not there).
fn gate_of(gate: &Path, controllers: &Path, resolved: Option<&Path>) -> Gate {
    let under = gate
        .strip_prefix(controllers)
        .ok()
        .or_else(|| resolved.and_then(|resolved| gate.strip_prefix(resolved).ok()));
    let first = under.and_then(|rest| match rest.components().next() {
        Some(Component::Normal(name)) => name.to_str().map(str::to_string),
        _ => None,
    });
    let Some(name) = first else {
        return Gate::Skipped(format!(
            "its gate {} is not under {}",
            gate.display(),
            controllers.display()
        ));
    };
    if name.strip_suffix(".prev").is_some() {
        return Gate::Skipped(format!(
            "its gate {} is under {name}, the previous controller, not a current one",
            gate.display()
        ));
    }
    // Dot-prefixed entries directly under `controllers/` are controller
    // internal state, never a controller tree: `.pins/` holds the R4 P1 #1
    // GC pin markers (`<generation>.<pin-pid>`) and `.<name>.lock` files are
    // the per-name flock files. A gate path rooted there must be skipped, not
    // classified as a built generation or a controller (Codex R4 P2a).
    if name.starts_with('.') {
        return Gate::Skipped(format!(
            "its gate {} is under {name}, controller-internal metadata (for example .pins/), not a controller",
            gate.display()
        ));
    }
    let path = controllers.join(&name);
    let built = match fs::symlink_metadata(&path) {
        Ok(meta) => !meta.file_type().is_symlink() && meta.is_dir(),
        Err(_) => is_built_name(&name),
    };
    if built {
        return Gate::Skipped(format!(
            "its gate {} is under {name}, a built tree, not a controller's current link",
            gate.display()
        ));
    }
    Gate::Controller(name)
}

/// A built tree's name under `controllers/`, as deploy/controller.sh
/// publishes it: the primary `<name>-<commit40>`, the content-addressed
/// generation `<name>-<commit40>-<gate8>` (first 8 hex of the supplied
/// gate's SHA-256) and its collision fallback
/// `<name>-<commit40>-<gate8>.g<N>` (`N >= 2`). The commit is always the
/// full 40-hex id; the suffixes are peeled off before validating it.
fn is_built_name(name: &str) -> bool {
    let mut rest = name;
    // Peel the collision fallback `.g<N>` (controller.sh allocates
    // `.g2`..`.g12`; accept any non-zero decimal run).
    if let Some((head, suffix)) = rest.rsplit_once(".g")
        && !suffix.is_empty()
        && suffix.bytes().all(|b| b.is_ascii_digit())
        && suffix != "0"
    {
        rest = head;
    }
    // Peel the optional 8-hex gate content suffix.
    if let Some((head, tail)) = rest.rsplit_once('-')
        && tail.len() == 8
        && tail.bytes().all(|b| b.is_ascii_hexdigit())
    {
        rest = head;
    }
    // The remainder must be `<non-empty name>-<40 hex commit>`.
    rest.rsplit_once('-').is_some_and(|(stem, commit)| {
        !stem.is_empty() && commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// What every controller of one run is drilled with.
struct Drilled<'a> {
    controllers: &'a Path,
    scratch: &'a Path,
    mirrors: &'a Mirrors,
    bundle: &'a Bundle,
    run: i64,
    started: Instant,
}

/// One controller drilled, as its record, and its trees said.
#[allow(clippy::too_many_lines)] // one controller: source selection, LIVE/HELD legs, category and record assembly arm by arm
fn drill_one(drilled: &Drilled<'_>, name: &str, named: &Named) -> (Value, String) {
    let Drilled {
        controllers,
        scratch,
        mirrors,
        bundle,
        run,
        started,
    } = *drilled;
    let link = controllers.join(name);
    let source = if named.sources.len() == 1 {
        named.sources.iter().next().cloned().unwrap_or_default()
    } else {
        String::new()
    };
    let (current, prev, reason) = if named.sources.len() != 1 {
        let reason = format!(
            "its missions name {} sources, not one: {}",
            named.sources.len(),
            named
                .sources
                .iter()
                .map(|source| format!("{source:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        (
            Tree::unread("", CATEGORY_SOURCE_CONFIGURATION, &reason),
            None,
            Some(reason),
        )
    } else if source.is_empty() {
        let reason = "its missions name no source".to_string();
        (
            Tree::unread("", CATEGORY_SOURCE_CONFIGURATION, &reason),
            None,
            Some(reason),
        )
    } else if fs::symlink_metadata(&link).is_err() {
        let reason = format!("{} is not there", link.display());
        (
            Tree::unread("", CATEGORY_CONTROLLER_UNREADABLE, &reason),
            None,
            Some(reason),
        )
    } else {
        let mirror = match mirrors.get(&source) {
            Some(Ok(mirror)) => Ok(mirror.as_path()),
            Some(Err(error)) => Err(error.as_str()),
            None => Err("it was not restored"),
        };
        let current = drill_tree(
            &link,
            &source,
            mirror,
            &scratch.join(format!("{name}.current")),
        );
        let prev_link = controllers.join(format!("{name}.prev"));
        let prev = fs::symlink_metadata(&prev_link).is_ok().then(|| {
            drill_tree(
                &prev_link,
                &source,
                mirror,
                &scratch.join(format!("{name}.prev")),
            )
        });
        let reasons: Vec<String> = [
            current.why("current"),
            prev.as_ref().and_then(|p| p.why("prev")),
        ]
        .into_iter()
        .flatten()
        .collect();
        let reason = (!reasons.is_empty()).then(|| reasons.join("; "));
        (current, prev, reason)
    };
    let mismatches = current.mismatches() + prev.as_ref().map_or(0, Tree::mismatches);
    let said = format!(
        "current {}{}{}",
        current.commit,
        current.held_said(),
        prev.as_ref().map_or_else(String::new, |prev| format!(
            ", prev {}{}",
            prev.commit,
            prev.held_said()
        ))
    );
    let reason = reason.map_or_else(String::new, |reason| {
        format!("{name}: {reason}")
            .chars()
            .take(REASON_CHARS)
            .collect()
    });
    let failure_category = current
        .primary_category()
        .or_else(|| prev.as_ref().and_then(Tree::primary_category));
    let record = record(&Record {
        controller: name,
        missions: &named.missions,
        source: &source,
        reason: &reason,
        bundle,
        mismatches,
        failure_category,
        current: &current,
        prev: prev.as_ref(),
        run,
        duration_ms: elapsed_ms(started),
    });
    (record, said)
}

/// What one record is made of.
struct Record<'a> {
    controller: &'a str,
    missions: &'a [i64],
    source: &'a str,
    reason: &'a str,
    bundle: &'a Bundle,
    mismatches: usize,
    /// The record-level classification the alert router carries; None for a
    /// passing record.
    failure_category: Option<&'static str>,
    current: &'a Tree,
    prev: Option<&'a Tree>,
    run: i64,
    duration_ms: i64,
}

/// A `backup.drilled.controllers` record: the drill record's fields (the
/// bundle its sources were restored from), the run's start, the
/// controller, its missions and source, its current tree and its previous
/// one (null when there is none; each with `live` and `held`), what was
/// left out, and the failure classification (PR #523).
fn record(record: &Record<'_>) -> Value {
    json!({
        "type": TYPE,
        "ok": record.reason.is_empty(),
        "reason": record.reason,
        "bundle": record.bundle.key,
        "bundle_event_id": record.bundle.event_id,
        "mismatches": record.mismatches,
        "duration_ms": record.duration_ms,
        "run": record.run,
        "controller": record.controller,
        "missions": record.missions,
        "source": record.source,
        "failure_category": record.failure_category,
        "current": record.current.json(),
        "prev": record.prev.map_or(Value::Null, Tree::json),
        "left_out": LEFT_OUT,
    })
}

/// The tree a link points at, compared with `git archive` of the commit
/// its `.controller` names, extracted into `into` (LIVE); then HELD
/// against `mirror`, the source restored from the backup (or why it could
/// not be). The LIVE leg's failure is classified and persisted but never
/// short-circuits HELD (PR #523): the record must always say what the
/// backup holds of the stamped commit.
fn drill_tree(link: &Path, source: &str, mirror: Result<&Path, &str>, into: &Path) -> Tree {
    let dir = match link.canonicalize() {
        Ok(dir) => dir,
        Err(error) => {
            return Tree::unread(
                "",
                CATEGORY_CONTROLLER_UNREADABLE,
                &format!("{}: {error}", link.display()),
            );
        }
    };
    // Held open while it is read: deploy/controller.sh removes no
    // controller a process has an open file in.
    let _held = match File::open(&dir) {
        Ok(held) => held,
        Err(error) => {
            return Tree::unread(
                "",
                CATEGORY_CONTROLLER_UNREADABLE,
                &format!("{}: {error}", dir.display()),
            );
        }
    };
    let commit = match fs::read_to_string(dir.join(".controller")) {
        Ok(text) => text.trim().to_string(),
        Err(error) => {
            return Tree::unread(
                "",
                CATEGORY_CONTROLLER_UNREADABLE,
                &format!("{}/.controller: {error}", dir.display()),
            );
        }
    };
    if !(7..=64).contains(&commit.len()) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Tree::unread(
            "",
            CATEGORY_CONTROLLER_STAMP_INVALID,
            &format!("{}/.controller does not name a commit", dir.display()),
        );
    }
    // LIVE leg: archive the stamped commit from the live source and compare
    // the extracted tree with the controller directory. An archive failure
    // is classified (a missing commit object vs an unreadable repository)
    // and carried on the Tree; execution then falls through to HELD.
    let mut tree = match archive(source, &commit, into) {
        Ok(()) => match (entries(&dir), entries(into)) {
            (Ok(live), Ok(archived)) => {
                let report = compare_trees(&live, &archived);
                if report.lines.is_empty() {
                    Tree::matched(commit, live.len(), report.counts)
                } else {
                    Tree::mismatched(commit, live.len(), report)
                }
            }
            (Err(error), _) | (_, Err(error)) => {
                Tree::unread(&commit, CATEGORY_CONTROLLER_UNREADABLE, &error)
            }
        },
        Err(error) => Tree::unread(
            &commit,
            archive_failure_category(error.status, &error.stderr),
            &error.message,
        ),
    };
    // HELD always runs (or records why it could not), including after a
    // LIVE archive/classification failure: the failed 2026-12-03 leg used
    // to return here with `held: null` and no persisted archive error.
    match mirror {
        Ok(mirror) => match held(source, mirror, &tree.commit, into) {
            Ok(held) => tree.held = Some(held),
            Err(Unheld::None(why)) => tree.held_error = Some(cap_error(&why)),
            Err(Unheld::Failed(held, why)) => {
                tree.held = Some(*held);
                tree.held_error = Some(cap_error(&why));
            }
        },
        Err(error) => {
            tree.held_error = Some(cap_error(&format!(
                "the backup holds no commit of its history: {error}"
            )));
        }
    }
    tree
}

/// Why HELD failed.
enum Unheld {
    /// No commit compared (none held, or the histories cannot be read).
    None(String),
    /// X found, but its trees could not be compared. `Held` is boxed so the
    /// `Result<Held, Unheld>` error variant stays small for clippy's
    /// `result_large_err` (the report carries the differing-line vector).
    Failed(Box<Held>, String),
}

/// HELD for `commit`: X, the first commit of its history in the live
/// source (topological order) the restored `mirror` holds; `git archive X`
/// from each extracted beside `into` and compared.
#[allow(clippy::too_many_lines)] // sequential git discovery, lag math, two archives and the tree comparison, step by step
fn held(source: &str, mirror: &Path, commit: &str, into: &Path) -> Result<Held, Unheld> {
    let mirror_text = mirror.display().to_string();
    let listed = run_git(
        {
            let mut command = git();
            command
                .arg("--git-dir")
                .arg(mirror)
                .args(["rev-list", "--all"]);
            command
        },
        "git rev-list --all (the restored mirror)",
    )
    .map_err(Unheld::None)?;
    let holds: BTreeSet<&str> = listed.lines().collect();
    let history = run_git(
        {
            let mut command = git();
            command
                .args(["-C", source, "rev-list", "--topo-order"])
                .arg(commit);
            command
        },
        "git rev-list --topo-order (the live source)",
    )
    .map_err(Unheld::None)?;
    let Some(x) = history.lines().find(|line| holds.contains(line)) else {
        return Err(Unheld::None(
            "the backup holds no commit of its history".to_string(),
        ));
    };
    let lag_commits = run_git(
        {
            let mut command = git();
            command
                .args(["-C", source, "rev-list", "--count"])
                .arg(format!("{x}..{commit}"));
            command
        },
        "git rev-list --count",
    )
    .map_err(Unheld::None)?
    .trim()
    .parse::<u64>()
    .map_err(|error| Unheld::None(format!("git rev-list --count: {error}")))?;
    let times = run_git(
        {
            let mut command = git();
            command
                .args(["-C", source, "show", "-s", "--format=%ct"])
                .args([commit, x]);
            command
        },
        "git show --format=%ct",
    )
    .map_err(Unheld::None)?;
    let times: Vec<i64> = times
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect();
    let lag_hours = match times.as_slice() {
        [at, held_at] => ((at - held_at) / 3600).max(0),
        _ => 0,
    };
    let mut held = Held {
        commit: x.to_string(),
        lag_commits,
        lag_hours,
        files: 0,
        differing: Vec::new(),
        counts: DiffCounts::default(),
    };
    let base = into.as_os_str().to_string_lossy();
    let (from_mirror, from_source) = (
        PathBuf::from(format!("{base}.held-backup")),
        PathBuf::from(format!("{base}.held-live")),
    );
    if let Err(error) = archive(&mirror_text, x, &from_mirror) {
        return Err(Unheld::Failed(
            Box::new(held),
            format!("held {}: {error}", short(x)),
        ));
    }
    if let Err(error) = archive(source, x, &from_source) {
        return Err(Unheld::Failed(
            Box::new(held),
            format!("held {}: {error}", short(x)),
        ));
    }
    match (entries(&from_source), entries(&from_mirror)) {
        (Ok(live), Ok(backup)) => {
            let report = compare_trees(&live, &backup);
            held.files = backup.len();
            held.counts = report.counts;
            held.differing = report.lines;
            Ok(held)
        }
        (Err(error), _) | (_, Err(error)) => Err(Unheld::Failed(
            Box::new(held),
            format!("held {}: {error}", short(x)),
        )),
    }
}

/// Why a `git archive` / extraction failed, with the git process's exit
/// status when the archive command itself failed. The classifier keys on
/// rc128 plus the object wording; the status is preserved instead of
/// flattening every archive failure to a string.
///
/// `stderr` is the raw captured git stderr (empty for OS/`tar` failures);
/// classification uses it alone. `message` additionally embeds the formatted
/// source path (`git archive <commit> from <source>: <stderr>`), so a path
/// that itself contains words like "not a tree object" must not feed the
/// classifier (R3 P2: a non-git directory under such a path was misread as
/// `source_missing_commit`).
#[derive(Debug)]
struct ArchiveError {
    status: Option<i32>,
    message: String,
    stderr: String,
}

impl std::fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Classify an archive failure from git's exit status and its stderr. The
/// 2026-12-03 controllers red was a stamped commit (`bca3fafc` /
/// `a36b6c10`) that never reached the stale source repository: git answers
/// rc128 `fatal: not a tree object: <full sha>` for a missing full id and
/// `fatal: not a valid object name` for a short one. A rc128 without that
/// wording (for example `fatal: not a git repository`) and every other
/// status mean the source repository itself is unreadable/unusable.
fn archive_failure_category(status: Option<i32>, stderr: &str) -> &'static str {
    let missing_object =
        stderr.contains("not a tree object") || stderr.contains("not a valid object name");
    if status == Some(128) && missing_object {
        CATEGORY_SOURCE_MISSING_COMMIT
    } else {
        CATEGORY_SOURCE_REPO_UNREADABLE
    }
}

/// `git archive <commit>` of `source`, extracted into the new directory
/// `into`.
fn archive(source: &str, commit: &str, into: &Path) -> Result<(), ArchiveError> {
    let what = format!("git archive {commit} from {source}");
    fs::create_dir(into).map_err(|error| ArchiveError {
        status: None,
        message: format!("{}: {error}", into.display()),
        stderr: String::new(),
    })?;
    let mut git = git();
    git.arg("-C")
        .arg(source)
        .args(["archive", "--format=tar", commit])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut archiver = git.spawn().map_err(|error| ArchiveError {
        status: None,
        message: format!("{what}: {error}"),
        stderr: String::new(),
    })?;
    let Some(stream) = archiver.stdout.take() else {
        return Err(ArchiveError {
            status: None,
            message: format!("{what}: no output"),
            stderr: String::new(),
        });
    };
    let tar = std::process::Command::new("tar")
        .args(["-x", "-p", "-f", "-", "-C"])
        .arg(into)
        .stdin(stream)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| ArchiveError {
            status: None,
            message: format!("tar -x: {error}"),
            stderr: String::new(),
        })?;
    let git_out = archiver.wait_with_output().map_err(|error| ArchiveError {
        status: None,
        message: format!("{what}: {error}"),
        stderr: String::new(),
    })?;
    if !git_out.status.success() {
        let stderr = String::from_utf8_lossy(&git_out.stderr).trim().to_string();
        return Err(ArchiveError {
            status: git_out.status.code(),
            message: format!("{what}: {stderr}"),
            stderr,
        });
    }
    if !tar.status.success() {
        return Err(ArchiveError {
            status: None,
            message: format!(
                "{what}: tar -x: {}",
                String::from_utf8_lossy(&tar.stderr).trim()
            ),
            stderr: String::new(),
        });
    }
    Ok(())
}

/// Whether `path` (relative) is left out of the compare by path alone.
fn left_out(path: &str) -> bool {
    LEFT_OUT.iter().any(|left| {
        path == *left
            || path
                .strip_prefix(left)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Strict generated `LEFT_OUT` paths `(path, require_exec)` allowed only as regular files.
const STRICT_GENERATED: [(&str, bool); 4] = [
    (".controller-slots", false),
    (GATE_SLOTS[0], true),
    (GATE_SLOTS[1], true),
    (GATE_SLOTS[2], true),
];

fn strict_exec(relative: &str) -> Option<bool> {
    STRICT_GENERATED
        .iter()
        .find_map(|&(p, r)| (p == relative).then_some(r))
}

/// Every file, symlink and other non-directory under `root`, by its path
/// relative to it, symlinks never followed; [`LEFT_OUT`] not read.
fn entries(root: &Path) -> Result<BTreeMap<String, Entry>, String> {
    let mut found = BTreeMap::new();
    let mut pending = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = pending.pop() {
        let listing = fs::read_dir(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        for item in listing {
            let item = item.map_err(|error| format!("{}: {error}", dir.display()))?;
            let name = item.file_name();
            let name = name.to_string_lossy();
            let relative = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            let path = item.path();
            let strict = strict_exec(&relative);
            let compare = strict.is_some_and(|req| {
                fs::symlink_metadata(&path)
                    .is_ok_and(|m| !(m.file_type().is_file() && (!req || executable(&m))))
            });
            if left_out(&relative) && !compare {
                continue;
            }
            let meta = fs::symlink_metadata(&path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            let kind = meta.file_type();
            let entry = if kind.is_dir() {
                // A directory at a strict generated path is drift; its subtree stays skipped.
                if strict.is_some() {
                    found.insert(relative.clone(), Entry::Other);
                }
                pending.push((path, relative));
                continue;
            } else if kind.is_symlink() {
                Entry::Link(
                    fs::read_link(&path).map_err(|error| format!("{}: {error}", path.display()))?,
                )
            } else if kind.is_file() {
                Entry::File {
                    executable: executable(&meta),
                    sha256: sha256_file(&path)?,
                }
            } else {
                Entry::Other
            };
            found.insert(relative, entry);
        }
    }
    Ok(found)
}

#[cfg(unix)]
fn executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn executable(_meta: &fs::Metadata) -> bool {
    false
}

/// Which facet a difference line contributes to. A File/File change with
/// both bytes and mode different contributes two facets.
#[derive(Clone, Copy)]
enum DiffFacet {
    LiveOnly,
    ArchiveOnly,
    ChangedBytes,
    ModeOrSymlink,
}

/// Every path whose entry differs between the live tree and the commit's,
/// in path order, named with how, together with the four facet counters
/// ([`DiffCounts`]). The difference wording is the stable contract the
/// nightly 198/199 scenarios grep for.
fn compare_trees(live: &BTreeMap<String, Entry>, archived: &BTreeMap<String, Entry>) -> DiffReport {
    let paths: BTreeSet<&String> = live.keys().chain(archived.keys()).collect();
    let mut report = DiffReport::default();
    for path in paths {
        let (how, facets) = match (live.get(path), archived.get(path)) {
            (Some(_), None) => ("not in the commit".to_string(), vec![DiffFacet::LiveOnly]),
            (None, Some(_)) => (
                "not in the live tree".to_string(),
                vec![DiffFacet::ArchiveOnly],
            ),
            (Some(a), Some(b)) if a == b && *a != Entry::Other => continue,
            (
                Some(Entry::File {
                    executable: x1,
                    sha256: s1,
                }),
                Some(Entry::File {
                    executable: x2,
                    sha256: s2,
                }),
            ) => {
                let mut how = Vec::new();
                let mut facets = Vec::new();
                if s1 != s2 {
                    how.push("other bytes");
                    facets.push(DiffFacet::ChangedBytes);
                }
                if x1 != x2 {
                    how.push("the executable bit differs");
                    facets.push(DiffFacet::ModeOrSymlink);
                }
                (how.join(", "), facets)
            }
            (Some(Entry::Link(_)), Some(Entry::Link(_))) => (
                "the symlink's target differs".to_string(),
                vec![DiffFacet::ModeOrSymlink],
            ),
            (Some(Entry::File { .. }), Some(Entry::Link(_))) => (
                "a file live, a symlink in the commit".to_string(),
                vec![DiffFacet::ModeOrSymlink],
            ),
            (Some(Entry::Link(_)), Some(Entry::File { .. })) => (
                "a symlink live, a file in the commit".to_string(),
                vec![DiffFacet::ModeOrSymlink],
            ),
            _ => (
                "neither a file nor a symlink".to_string(),
                vec![DiffFacet::ModeOrSymlink],
            ),
        };
        for facet in facets {
            match facet {
                DiffFacet::LiveOnly => report.counts.live_only += 1,
                DiffFacet::ArchiveOnly => report.counts.archive_only += 1,
                DiffFacet::ChangedBytes => report.counts.changed_bytes += 1,
                DiffFacet::ModeOrSymlink => report.counts.mode_or_symlink += 1,
            }
        }
        report.lines.push(format!("{path}: {how}"));
    }
    report
}

/// Line-only view of [`compare_trees`] for the unit tests that assert the
/// exact difference wording and ordering.
#[cfg(test)]
fn differences(live: &BTreeMap<String, Entry>, archived: &BTreeMap<String, Entry>) -> Vec<String> {
    compare_trees(live, archived).lines
}

#[cfg(test)]
mod tests {
    use super::{Entry, GATE_SLOTS, LEFT_OUT, differences, entries, is_built_name, left_out};
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};

    fn write(root: &Path, path: &str, text: &str, mode: u32) {
        let file = root.join(path);
        fs::create_dir_all(file.parent().expect("a parent")).expect("mkdir");
        fs::write(&file, text).expect("write");
        fs::set_permissions(&file, fs::Permissions::from_mode(mode)).expect("chmod");
    }

    fn tree(root: &Path) {
        write(root, "README.md", "readme\n", 0o644);
        write(root, "rsi/scenarios/001.sh", "#!/bin/sh\n", 0o755);
        write(root, "a/same.txt", "same\n", 0o644);
        symlink("README.md", root.join("LINK")).expect("symlink");
        symlink("README.md", root.join("kind")).expect("symlink");
    }

    #[test]
    fn gate_of_skips_dot_prefixed_pins_metadata_directory() {
        // Codex R4 P2a (paired with R4 P1 #1): deploy/controller.sh keeps GC
        // pin markers under `controllers/.pins/<generation>.<pin-pid>`. That
        // internal metadata directory must be skipped by gate classification
        // (never read as a controller or a built generation), while a normal
        // current-controller symlink still classifies as its controller.
        let base = std::env::temp_dir().join(format!(
            "spawn-r4-pins-{}-{}",
            std::process::id(),
            super::super::super::random_hex(4).expect("random")
        ));
        let controllers = base.join("controllers");
        let pins = controllers.join(".pins");
        fs::create_dir_all(&pins).expect("mkdir .pins");
        // One live-pin marker for a read-only generation (empty marker file).
        write(
            &pins,
            "spawn-0123456789abcdef0123456789abcdef01234567.12345",
            "",
            0o644,
        );
        let gate_under_pins =
            pins.join("spawn-0123456789abcdef0123456789abcdef01234567.12345/bin/spawn-gate");
        match super::gate_of(&gate_under_pins, &controllers, None) {
            super::Gate::Skipped(why) => assert!(
                why.contains(".pins") || why.contains("metadata"),
                "unexpected .pins skip reason: {why}"
            ),
            super::Gate::Controller(other) => {
                panic!("expected Skipped for a gate under .pins, got Controller({other:?})")
            }
        }
        // The dot-directory name is not a built generation name either.
        assert!(!is_built_name(".pins"));
        // A regular current-controller symlink is still classified normally.
        symlink(
            "spawn-0123456789abcdef0123456789abcdef01234567",
            controllers.join("spawn"),
        )
        .expect("controller symlink");
        let gate = controllers.join("spawn/bin/spawn-gate");
        assert!(matches!(
            super::gate_of(&gate, &controllers, None),
            super::Gate::Controller(name) if name == "spawn"
        ));
        fs::remove_dir_all(&base).expect("clean up");
    }

    #[test]
    fn the_tree_compare_names_every_kind_of_difference() {
        let base = std::env::temp_dir().join(format!(
            "spawn-198-compare-{}-{}",
            std::process::id(),
            super::super::super::random_hex(4).expect("random")
        ));
        let (live, archived) = (base.join("live"), base.join("archived"));
        tree(&live);
        tree(&archived);
        // What the controller adds is left out, on either side.
        write(&live, ".controller", "abc\n", 0o644);
        write(&live, ".deps", "0\n", 0o644);
        write(&live, "web/node_modules/x/index.js", "x\n", 0o644);
        assert!(left_out("web/node_modules") && left_out("web/node_modules/x/index.js"));
        assert!(!left_out("web/node_modules2") && !left_out(".depsx"));
        let equal = differences(
            &entries(&live).expect("live"),
            &entries(&archived).expect("archived"),
        );
        assert_eq!(equal, Vec::<String>::new(), "equal trees: none");

        write(&live, "README.md", "readme, changed\n", 0o644);
        fs::set_permissions(
            live.join("rsi/scenarios/001.sh"),
            fs::Permissions::from_mode(0o644),
        )
        .expect("chmod");
        fs::remove_file(live.join("LINK")).expect("rm");
        symlink("rsi", live.join("LINK")).expect("symlink");
        fs::remove_file(live.join("a/same.txt")).expect("rm");
        write(&live, "b/extra.txt", "extra\n", 0o644);
        fs::remove_file(live.join("kind")).expect("rm");
        write(&live, "kind", "readme\n", 0o644);
        let differing = differences(
            &entries(&live).expect("live"),
            &entries(&archived).expect("archived"),
        );
        assert_eq!(
            differing,
            vec![
                "LINK: the symlink's target differs".to_string(),
                "README.md: other bytes".to_string(),
                "a/same.txt: not in the live tree".to_string(),
                "b/extra.txt: not in the commit".to_string(),
                "kind: a file live, a symlink in the commit".to_string(),
                "rsi/scenarios/001.sh: the executable bit differs".to_string(),
            ]
        );
        fs::remove_dir_all(&base).expect("clean up");
    }

    #[test]
    fn generated_spawn_gate_binary_is_allowlisted_but_a_symlink_is_compared() {
        let base = std::env::temp_dir().join(format!(
            "spawn-198-gate-allow-{}-{}",
            std::process::id(),
            super::super::super::random_hex(4).expect("random")
        ));
        let live = base.join("live");
        let archived = base.join("archived");
        fs::create_dir_all(&live).expect("live dir");
        fs::create_dir_all(&archived).expect("archived dir");
        write(&live, "README.md", "readme\n", 0o644);
        write(&archived, "README.md", "readme\n", 0o644);

        // The generated controller gate is the regular executable artifact
        // deploy/controller.sh installs: path-allowlisted and skipped.
        write(&live, "bin/spawn-gate", "#!/bin/sh\necho gate\n", 0o755);
        assert!(left_out("bin/spawn-gate"));
        assert!(left_out("bin/spawn-gate/anything"));
        let live_entries = entries(&live).expect("live entries");
        assert!(
            !live_entries.contains_key("bin/spawn-gate"),
            "the regular generated binary must be left out of the compare"
        );
        let archived_entries = entries(&archived).expect("archived entries");
        assert!(
            differences(&live_entries, &archived_entries).is_empty(),
            "the generated binary alone must not be drift"
        );

        // A symlink (or any non-regular entry) at the same path is NOT the
        // installed artifact: it stays in the compare and is reported as
        // drift against the commit's tree (fail-closed).
        fs::remove_file(live.join("bin/spawn-gate")).expect("remove regular gate");
        symlink("../../etc/hosts", live.join("bin/spawn-gate")).expect("symlink at bin/spawn-gate");
        let live_entries = entries(&live).expect("live entries with symlink");
        assert!(
            live_entries.contains_key("bin/spawn-gate"),
            "a symlink at bin/spawn-gate must be compared, not allowlisted"
        );
        let differing = differences(&live_entries, &archived_entries);
        assert!(
            differing
                .iter()
                .any(|line| line == "bin/spawn-gate: not in the commit"),
            "expected bin/spawn-gate drift, got {differing:?}"
        );

        // A regular file WITHOUT any execute bit is not the installed
        // `install -m 0755` artifact either: it stays in the compare and
        // is reported as drift (R3 P2a).
        fs::remove_file(live.join("bin/spawn-gate")).expect("remove symlink gate");
        write(&live, "bin/spawn-gate", "#!/bin/sh\necho gate\n", 0o644);
        let live_entries = entries(&live).expect("live entries with non-executable gate");
        assert!(
            matches!(
                live_entries.get("bin/spawn-gate"),
                Some(Entry::File {
                    executable: false,
                    ..
                })
            ),
            "a 0644 regular gate must be compared as a non-executable file"
        );
        let differing = differences(&live_entries, &archived_entries);
        assert!(
            differing
                .iter()
                .any(|line| line == "bin/spawn-gate: not in the commit"),
            "a non-executable regular gate must be drift, got {differing:?}"
        );

        // A directory exactly at bin/spawn-gate is recorded as Other (so it
        // is drift) while its whole subtree stays LEFT_OUT-skipped.
        fs::remove_file(live.join("bin/spawn-gate")).expect("remove 0644 gate");
        fs::create_dir_all(live.join("bin/spawn-gate")).expect("gate directory");
        write(&live, "bin/spawn-gate/inner", "not a gate\n", 0o644);
        let live_entries = entries(&live).expect("live entries with gate directory");
        assert!(
            matches!(live_entries.get("bin/spawn-gate"), Some(Entry::Other)),
            "a directory at bin/spawn-gate must be an Other entry, got {:?}",
            live_entries.get("bin/spawn-gate")
        );
        assert!(
            !live_entries.contains_key("bin/spawn-gate/inner"),
            "contents under the gate directory stay left out"
        );
        let differing = differences(&live_entries, &archived_entries);
        assert!(
            differing
                .iter()
                .any(|line| line == "bin/spawn-gate: not in the commit"),
            "a directory at bin/spawn-gate must be drift, got {differing:?}"
        );

        // The genuine 0755 artifact is allowlisted again after the bad
        // entries are replaced.
        fs::remove_dir_all(live.join("bin/spawn-gate")).expect("remove gate directory");
        write(&live, "bin/spawn-gate", "#!/bin/sh\necho gate\n", 0o755);
        let live_entries = entries(&live).expect("live entries with real gate");
        assert!(
            !live_entries.contains_key("bin/spawn-gate"),
            "the executable regular generated binary must be left out"
        );
        assert!(
            differences(&live_entries, &archived_entries).is_empty(),
            "the real generated binary alone must not be drift"
        );
        fs::remove_dir_all(&base).expect("clean up");
    }

    #[test]
    fn gate_slots_constants_match_the_recorded_left_out_contract() {
        // The record serializes LEFT_OUT in array order and the nightly
        // 198.sh pins the exact JSON; the three gate slots must be the
        // trailing entries in GATE_SLOTS order.
        assert_eq!(GATE_SLOTS.len(), 3);
        assert_eq!(LEFT_OUT.len(), 7);
        assert_eq!(
            &LEFT_OUT[..3],
            [".controller", ".deps", ".controller-slots"]
        );
        assert_eq!(LEFT_OUT[3], "web/node_modules");
        for slot in GATE_SLOTS {
            assert!(
                LEFT_OUT.contains(&slot),
                "gate slot {slot} must be in LEFT_OUT"
            );
            assert!(left_out(slot), "left_out({slot}) must be true");
            assert!(
                left_out(&format!("{slot}/inner")),
                "the subtree under {slot} must be left out"
            );
        }
        assert_eq!(
            &LEFT_OUT[4..7],
            GATE_SLOTS.as_slice(),
            "LEFT_OUT's trailing three entries must be GATE_SLOTS in order"
        );
        // The legacy prefix rule must not accidentally claim the arch slots
        // through the `bin/spawn-gate` prefix: the dash suffix is not a path
        // separator, so each arch slot is matched by its own exact entry.
        assert!(!left_out("bin/spawn-gate-extra"));
        assert!(left_out("bin/spawn-gate-linux-x86_64"));
        assert!(left_out("bin/spawn-gate-linux-aarch64"));
        assert!(left_out(".controller-slots") && left_out(".controller-slots/x"));
        assert!(!left_out(".controller-slots-extra"));
    }

    #[test]
    fn per_arch_gate_slots_use_the_same_strict_allowlist_rule() {
        // The two pinned per-architecture slots must behave exactly like the
        // legacy `bin/spawn-gate` slot: strict regular 0755 artifact is
        // allowlisted; a symlink, a 0644 regular file or a directory at the
        // slot path is compared and named as drift (fail-closed).
        for slot in [
            "bin/spawn-gate-linux-x86_64",
            "bin/spawn-gate-linux-aarch64",
        ] {
            let base = std::env::temp_dir().join(format!(
                "spawn-198-gate-arch-{}-{}-{}",
                std::process::id(),
                slot.replace('/', "-"),
                super::super::super::random_hex(4).expect("random")
            ));
            let live = base.join("live");
            let archived = base.join("archived");
            fs::create_dir_all(&live).expect("live dir");
            fs::create_dir_all(&archived).expect("archived dir");
            write(&live, "README.md", "readme\n", 0o644);
            write(&archived, "README.md", "readme\n", 0o644);

            // Strict installed artifact: skipped, no drift.
            write(&live, slot, "#!/bin/sh\necho arch-gate\n", 0o755);
            let live_entries = entries(&live).expect("live entries");
            assert!(
                !live_entries.contains_key(slot),
                "{slot}: the regular generated binary must be left out"
            );
            assert!(
                differences(&live_entries, &entries(&archived).expect("archived")).is_empty(),
                "{slot}: the generated binary alone must not be drift"
            );

            // Symlink at the slot: compared and named.
            fs::remove_file(live.join(slot)).expect("remove regular slot");
            symlink("../../etc/hosts", live.join(slot))
                .unwrap_or_else(|e| panic!("symlink at {slot}: {e}"));
            let live_entries = entries(&live).expect("live entries with symlink");
            assert!(
                live_entries.contains_key(slot),
                "{slot}: a symlink must be compared, not allowlisted"
            );
            let differing = differences(&live_entries, &entries(&archived).expect("archived"));
            assert!(
                differing
                    .iter()
                    .any(|line| line == &format!("{slot}: not in the commit")),
                "{slot}: expected the slot drift line, got {differing:?}"
            );

            // 0644 regular file: compared as non-executable File and named.
            fs::remove_file(live.join(slot)).expect("remove symlink slot");
            write(&live, slot, "#!/bin/sh\necho arch-gate\n", 0o644);
            let live_entries = entries(&live).expect("live entries with 0644 slot");
            assert!(
                matches!(
                    live_entries.get(slot),
                    Some(Entry::File {
                        executable: false,
                        ..
                    })
                ),
                "{slot}: a 0644 regular gate must be compared as non-executable"
            );
            let differing = differences(&live_entries, &entries(&archived).expect("archived"));
            assert!(
                differing
                    .iter()
                    .any(|line| line == &format!("{slot}: not in the commit")),
                "{slot}: a non-executable gate must be drift, got {differing:?}"
            );

            // Directory at the slot: Other drift, children stay skipped.
            fs::remove_file(live.join(slot)).expect("remove 0644 slot");
            fs::create_dir_all(live.join(slot)).expect("slot directory");
            write(&live, &format!("{slot}/inner"), "not a gate\n", 0o644);
            let live_entries = entries(&live).expect("live entries with slot directory");
            assert!(
                matches!(live_entries.get(slot), Some(Entry::Other)),
                "{slot}: a directory must be an Other entry, got {:?}",
                live_entries.get(slot)
            );
            assert!(
                !live_entries.contains_key(&format!("{slot}/inner")),
                "{slot}/inner must stay left out"
            );
            let differing = differences(&live_entries, &entries(&archived).expect("archived"));
            assert!(
                differing
                    .iter()
                    .any(|line| line == &format!("{slot}: not in the commit")),
                "{slot}: a directory at the slot must be drift, got {differing:?}"
            );

            fs::remove_dir_all(&base).expect("clean up");
        }
    }

    #[test]
    fn all_three_gate_slots_together_are_allowlisted() {
        // A real multi-arch controller generation carries the legacy slot
        // plus both arch slots as strict 0755 regular files: the drill must
        // see zero gate drift and no gate keys in the compared entries.
        let base = std::env::temp_dir().join(format!(
            "spawn-198-gate-all-{}-{}",
            std::process::id(),
            super::super::super::random_hex(4).expect("random")
        ));
        let live = base.join("live");
        let archived = base.join("archived");
        fs::create_dir_all(&live).expect("live dir");
        fs::create_dir_all(&archived).expect("archived dir");
        write(&live, "README.md", "readme\n", 0o644);
        write(&archived, "README.md", "readme\n", 0o644);
        for (i, slot) in GATE_SLOTS.into_iter().enumerate() {
            write(&live, slot, &format!("#!/bin/sh\necho gate-{i}\n"), 0o755);
        }
        let live_entries = entries(&live).expect("live entries");
        for slot in GATE_SLOTS {
            assert!(
                !live_entries.contains_key(slot),
                "strict installed slot {slot} must be skipped"
            );
        }
        assert!(
            differences(&live_entries, &entries(&archived).expect("archived")).is_empty(),
            "all three installed gate slots together must not be drift"
        );
        fs::remove_dir_all(&base).expect("clean up");
    }

    #[test]
    fn controller_slots_manifest_regular_passes_but_symlink_and_dir_drift() {
        let base = drill_base("controller-slots");
        let (source, mirror, commit) = git_fixture(&base, &[("README.md", "readme\n", 0o644)]);
        let src = source.display().to_string();
        let ctrl = live_controller(&base, &commit, &[("README.md", "readme\n", 0o644)]);
        let manifest = format!("spawn-controller-slots-v1\n{commit}\n");
        write(&ctrl, ".controller-slots", &manifest, 0o444);
        assert_eq!(entries(&ctrl).expect("ok").len(), 1);
        let ok = super::drill_tree(&ctrl, &src, Ok(mirror.as_path()), &base.join("ok"));
        assert!(ok.live_ok() && ok.category.is_none() && ok.counts == super::DiffCounts::default());

        let bad = ctrl.join(".controller-slots");
        fs::remove_file(&bad).expect("rm regular");
        symlink("../../../../etc/hosts", &bad).expect("symlink");
        let sym = super::drill_tree(&ctrl, &src, Ok(mirror.as_path()), &base.join("sym"));
        assert_eq!(sym.category, Some(super::CATEGORY_TREE_MISMATCH));
        assert_eq!(sym.differing, [".controller-slots: not in the commit"]);

        fs::remove_file(&bad).expect("rm symlink");
        write(&ctrl, ".controller-slots/inner", "x\n", 0o644);
        let dir_entries = entries(&ctrl).expect("dir");
        assert!(!dir_entries.contains_key(".controller-slots/inner"));
        let dir = super::drill_tree(&ctrl, &src, Ok(mirror.as_path()), &base.join("dir"));
        assert_eq!(dir.category, Some(super::CATEGORY_TREE_MISMATCH));
        assert_eq!(dir.differing, [".controller-slots: not in the commit"]);
        fs::remove_dir_all(&base).expect("clean up");
    }

    #[test]
    fn built_name_recognizes_commit_and_generation_suffixes() {
        let commit = "3baa81022a6393267f1900e61cb67d880f9b5fdb";
        // Primary `<name>-<commit40>`.
        assert!(is_built_name(&format!("spawn-{commit}")));
        // Content-addressed generation `<name>-<commit40>-<gate8>`.
        assert!(is_built_name(&format!("spawn-{commit}-ed15b14e")));
        // Collision fallback `.g<N>`, including a multi-digit N and a
        // multi-dash controller name.
        assert!(is_built_name(&format!("spawn-{commit}-ed15b14e.g2")));
        assert!(is_built_name(&format!("supply-pa-{commit}-ab12cd34.g12")));
        // A bare `.g<N>` after the commit (no gate suffix) still parses.
        assert!(is_built_name(&format!("spawn-{commit}.g2")));

        // Not built trees.
        assert!(!is_built_name("spawn-short"));
        assert!(!is_built_name("spawn-3baa8102"));
        assert!(!is_built_name(&format!("spawn-{}", "z".repeat(40))));
        assert!(!is_built_name(&format!("spawn-{commit}-ed15b14")));
        assert!(!is_built_name(&format!("spawn-{commit}-ed15b14ex")));
        assert!(!is_built_name(&format!("spawn-{commit}-ed15b14e.g0")));
        assert!(!is_built_name("spawn-"));
        assert!(!is_built_name(""));
        // A controller name containing `.g<digits>` must not be peeled as
        // a collision suffix when the remainder is not a digit run.
        assert!(is_built_name(&format!("foo.g2-{commit}")));
    }

    /// A unique scratch base for one drill-tree fixture.
    fn drill_base(slug: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "spawn-pr523-{slug}-{}-{}",
            std::process::id(),
            super::super::super::random_hex(4).expect("random")
        ));
        fs::create_dir_all(&base).expect("fixture base");
        base
    }

    /// Build a real source worktree with one commit holding `files`
    /// `(path, text, mode)`, plus a bare `mirror.git` clone of it.
    /// Returns `(source path, mirror path, HEAD full sha)`.
    ///
    /// Test-owned git goes through [`crate::sources::test_git`] (the
    /// sanctioned test seam over `spawn_host::test_git_command`, which
    /// isolates the host's git configuration and supplies a test identity);
    /// test code must not name the controller's own git builder — the
    /// `sources::tests::every_controller_git_is_built_in_one_place` source
    /// audit pins that single-place rule. `-C <dir>` sets the work
    /// directory because the seam takes arguments only.
    fn git_fixture(base: &Path, files: &[(&str, &str, u32)]) -> (PathBuf, PathBuf, String) {
        let source = base.join("source");
        fs::create_dir_all(&source).expect("source dir");
        for (path, text, mode) in files {
            write(&source, path, text, *mode);
        }
        let source_dir = source.display().to_string();
        crate::sources::test_git(&["-C", &source_dir, "init", "-q"]).expect("git init");
        for (key, value) in [
            ("user.email", "spawn-test@example.invalid"),
            ("user.name", "spawn test"),
        ] {
            crate::sources::test_git(&["-C", &source_dir, "config", key, value])
                .unwrap_or_else(|error| panic!("git config {key}: {error}"));
        }
        crate::sources::test_git(&["-C", &source_dir, "add", "-A"]).expect("git add");
        crate::sources::test_git(&["-C", &source_dir, "commit", "-q", "-m", "fixture"])
            .expect("git commit (the fixture files are new)");
        let commit =
            crate::sources::test_git(&["-C", &source_dir, "rev-parse", "HEAD"]).expect("HEAD sha");
        assert_eq!(commit.len(), 40, "a full sha");
        let mirror = base.join("mirror.git");
        crate::sources::test_git(&[
            "clone",
            "-q",
            "--bare",
            &source.display().to_string(),
            &mirror.display().to_string(),
        ])
        .expect("git clone --bare");
        (source, mirror, commit)
    }

    /// A live controller directory whose `.controller` names `stamp`, with
    /// the given live files written at their modes.
    fn live_controller(base: &Path, stamp: &str, files: &[(&str, &str, u32)]) -> PathBuf {
        let ctrl = base.join("controllers/spawn");
        for (path, text, mode) in files {
            write(&ctrl, path, text, *mode);
        }
        write(&ctrl, ".controller", &format!("{stamp}\n"), 0o644);
        ctrl
    }

    #[test]
    fn drill_tree_classifies_missing_stamped_commit_and_still_runs_held() {
        // The 2026-12-03 red: the activated controller commits
        // (bca3fafc/a36b6c10) never reached the stale bare source, so
        // `git archive <full sha>` failed rc128 "not a tree object".
        // The old code returned early and the record carried `held: null`
        // with the archive error dropped from the serialized Tree.
        let base = drill_base("missing-commit");
        let (source, mirror, _commit) = git_fixture(&base, &[("README.md", "readme\n", 0o644)]);
        let missing = "b".repeat(40);
        let ctrl = live_controller(&base, &missing, &[("README.md", "readme\n", 0o644)]);
        let into = base.join("into-current");
        let tree = super::drill_tree(
            &ctrl,
            &source.display().to_string(),
            Ok(mirror.as_path()),
            &into,
        );
        let json = tree.json();
        assert_eq!(json["commit"], serde_json::json!(missing));
        assert_eq!(
            json["category"],
            serde_json::json!("source_missing_commit"),
            "the archive failure must be classified: {json}"
        );
        let error = json["error"].as_str().unwrap_or("");
        assert!(
            error.contains("not a tree object") || error.contains("not a valid object name"),
            "the archive error must be persisted in the Tree JSON: {error}"
        );
        // Item 2(b): HELD always runs; the old early return left both
        // `held` null and `held_error` absent.
        assert!(
            json["held_error"].is_string() || json["held"].is_object(),
            "HELD stamp coverage must be reported after the LIVE archive failure: {json}"
        );
        let why = tree.why("current").unwrap_or_default();
        assert!(
            why.contains("source_missing_commit"),
            "the reason summary must name the category: {why}"
        );
        fs::remove_dir_all(&base).expect("clean up");
    }

    #[test]
    fn drill_tree_classifies_an_unreadable_source_repo() {
        // A stamped commit in a source path that is not a git repository is
        // a different category from a missing commit object.
        let base = drill_base("unreadable-source");
        let plain = base.join("plain-source");
        fs::create_dir_all(&plain).expect("plain source dir");
        let stamp = "c".repeat(40);
        let ctrl = live_controller(&base, &stamp, &[("README.md", "readme\n", 0o644)]);
        let into = base.join("into-current");
        let tree = super::drill_tree(
            &ctrl,
            &plain.display().to_string(),
            Err("it was not restored"),
            &into,
        );
        let json = tree.json();
        assert_eq!(
            json["category"],
            serde_json::json!("source_repo_unreadable"),
            "non-git source must be source_repo_unreadable: {json}"
        );
        let error = json["error"].as_str().unwrap_or("");
        assert!(
            error.contains("not a git repository") || error.contains("git archive"),
            "the source failure detail must survive: {error}"
        );
        assert!(
            json["held_error"].is_string(),
            "the unavailable mirror is reported as held_error: {json}"
        );
        fs::remove_dir_all(&base).expect("clean up");
    }

    #[test]
    fn archive_classifies_by_git_stderr_not_a_path_containing_the_object_word() {
        // Codex High CR R1 R3 P2: `ArchiveError.message` embeds the formatted
        // source path (`git archive <commit> from <source>: <stderr>`). A
        // non-git source directory whose PATH literally contains
        // "not a tree object" made the message-only classifier see the object
        // wording and misclassify git's rc128 `fatal: not a git repository`
        // as `source_missing_commit`. Classification must key on the captured
        // git stderr field alone.
        let base = drill_base("path-wording");
        let tricky = base.join("not a tree object");
        fs::create_dir_all(&tricky).expect("the tricky non-git source directory");
        let stamp = "d".repeat(40);
        let into = base.join("into-archive");
        let error = super::archive(&tricky.display().to_string(), &stamp, &into)
            .expect_err("git archive on a plain non-git directory fails");
        assert_eq!(error.status, Some(128), "git exits 128 for a non-repo");
        assert!(
            error.stderr.contains("not a git repository"),
            "the captured stderr is git's own wording: {:?}",
            error.stderr
        );
        assert!(
            error.message.contains("not a tree object"),
            "the formatted message still carries the source path that trips the old classifier: {}",
            error.message
        );
        assert_eq!(
            super::archive_failure_category(error.status, &error.stderr),
            super::CATEGORY_SOURCE_REPO_UNREADABLE,
            "classification must use stderr only, not the path-bearing message"
        );
        // The old message-based rule would have returned the missing-commit
        // category for this exact error; pin the contrast so the field split
        // is what carries the fix.
        assert_eq!(
            super::archive_failure_category(error.status, &error.message),
            super::CATEGORY_SOURCE_MISSING_COMMIT,
            "the path-laden message alone is the misleading input the R3 fix stops using"
        );

        // End-to-end through `drill_tree` (the production call site): the
        // persisted Tree category must be the stderr-based one even though
        // the persisted error detail (`Tree::unread`'s message) embeds the
        // source path that literally contains the object wording.
        let ctrl = live_controller(&base, &stamp, &[("README.md", "readme\n", 0o644)]);
        let into_tree = base.join("into-tree");
        let tree = super::drill_tree(
            &ctrl,
            &tricky.display().to_string(),
            Err("it was not restored"),
            &into_tree,
        );
        let json = tree.json();
        assert_eq!(
            json["category"],
            serde_json::json!(super::CATEGORY_SOURCE_REPO_UNREADABLE),
            "drill_tree must classify the tricky non-git path from git stderr: {json}"
        );
        assert!(
            json["error"]
                .as_str()
                .unwrap_or("")
                .contains("not a tree object"),
            "the path-laden message is still persisted as the Tree error detail: {json}"
        );
        fs::remove_dir_all(&base).expect("clean up");
    }

    #[test]
    fn drill_tree_reports_the_four_diff_facets_and_keeps_held_green() {
        // One fixture exercises every count facet at once:
        // extra live path (live_only), missing live path (archive_only),
        // changed bytes (changed_bytes), lost exec bit (mode_or_symlink).
        let base = drill_base("diff-counts");
        let (source, mirror, commit) = git_fixture(
            &base,
            &[
                ("README.md", "readme\n", 0o644),
                ("tool.sh", "#!/bin/sh\necho ok\n", 0o755),
                ("same.txt", "same\n", 0o644),
                ("gone.txt", "will be absent live\n", 0o644),
            ],
        );
        let ctrl = live_controller(
            &base,
            &commit,
            &[
                ("README.md", "readme, changed\n", 0o644),
                ("tool.sh", "#!/bin/sh\necho ok\n", 0o644),
                ("same.txt", "same\n", 0o644),
                ("extra-live.txt", "extra\n", 0o644),
            ],
        );
        let into = base.join("into-current");
        let tree = super::drill_tree(
            &ctrl,
            &source.display().to_string(),
            Ok(mirror.as_path()),
            &into,
        );
        let json = tree.json();
        let live = &json["live"];
        assert_eq!(live["ok"], serde_json::json!(false));
        assert_eq!(
            json["category"],
            serde_json::json!("tree_mismatch"),
            "{json}"
        );
        let counts = &live["counts"];
        assert_eq!(
            counts["live_only"],
            serde_json::json!(1),
            "live_only: {counts}"
        );
        assert_eq!(
            counts["archive_only"],
            serde_json::json!(1),
            "archive_only: {counts}"
        );
        assert_eq!(
            counts["changed_bytes"],
            serde_json::json!(1),
            "changed_bytes: {counts}"
        );
        assert_eq!(
            counts["mode_or_symlink"],
            serde_json::json!(1),
            "mode_or_symlink: {counts}"
        );
        // HELD at X = the stamped commit itself (mirror is the same
        // history): coverage and lag are reported and the HELD compare is
        // green even though LIVE drifted.
        assert_eq!(json["held"]["commit"], serde_json::json!(commit));
        assert_eq!(json["held"]["lag_commits"], serde_json::json!(0));
        assert_eq!(json["held"]["ok"], serde_json::json!(true), "{json}");
        let why = tree.why("current").unwrap_or_default();
        assert!(why.contains("tree_mismatch"), "why names category: {why}");
        assert!(
            why.contains("live-only 1") && why.contains("archive-only 1"),
            "why must split one-sided paths: {why}"
        );
        assert!(
            why.contains("changed bytes 1") && why.contains("mode/symlink 1"),
            "why must name byte/mode facets: {why}"
        );
        // The old misleading "N of <live files>" union wording is gone.
        assert!(
            !why.contains("of 4 live paths differ"),
            "the union count must not be presented as live paths: {why}"
        );
        fs::remove_dir_all(&base).expect("clean up");
    }
}
