//! `spawn backup restore-drill --only controllers` (objectives 198, 199): LIVE & HELD controller drills.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;

use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::{
    Bundle, DrillDir, Mirrors, NAMED, REASON_CHARS, elapsed_ms, git, git_dir_run, restore_sources,
    run_git,
};
use crate::backup::{Settings, sha256_file};

pub(super) const GATE_SLOTS: [&str; 3] = [
    "bin/spawn-gate",
    "bin/spawn-gate-linux-x86_64",
    "bin/spawn-gate-linux-aarch64",
];

pub(super) const LEFT_OUT: [&str; 7] = [
    ".controller",
    ".deps",
    ".controller-slots",
    "web/node_modules",
    "bin/spawn-gate",
    "bin/spawn-gate-linux-x86_64",
    "bin/spawn-gate-linux-aarch64",
];

/// Paths `deploy/controller.sh` overlays into external mission controllers.
/// A live-only entry under one of these is the controller harness, not drift;
/// when the same path is tracked in the commit it is still compared strictly.
pub(super) const HARNESS_OVERLAY_PATHS: [&str; 7] = [
    "deploy/gate",
    "deploy/gate-env.sh",
    "scripts/rsi",
    "scripts/disk.sh",
    "scripts/stage.sh",
    "scripts/pg-url.sh",
    "scripts/oge-runtime",
];

pub(super) const CONTROLLERS: &str = "controllers";
const TYPE: &str = "backup.drilled.controllers";

const CATEGORY_SOURCE_MISSING_COMMIT: &str = "source_missing_commit";
const CATEGORY_SOURCE_REPO_UNREADABLE: &str = "source_repo_unreadable";
const CATEGORY_TREE_MISMATCH: &str = "tree_mismatch";
const CATEGORY_CONTROLLER_UNREADABLE: &str = "controller_unreadable";
const CATEGORY_CONTROLLER_STAMP_INVALID: &str = "controller_stamp_invalid";
const CATEGORY_SOURCE_CONFIGURATION: &str = "source_configuration";
const CATEGORY_HELD_COVERAGE_FAILED: &str = "held_coverage_failed";
const CATEGORY_HELD_TREE_MISMATCH: &str = "held_tree_mismatch";
const CATEGORY_BACKUP_RESTORE_UNAVAILABLE: &str = "backup_restore_unavailable";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
    File { executable: bool, sha256: String },
    Link(PathBuf),
    Other,
}

#[derive(Debug, Default)]
struct Named {
    missions: Vec<i64>,
    sources: BTreeSet<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Gate {
    Controller(String),
    Skipped(String),
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct DiffCounts {
    live_only: usize,
    archive_only: usize,
    changed_bytes: usize,
    mode_or_symlink: usize,
}

impl DiffCounts {
    fn json(&self) -> Value {
        json!({
            "live_only": self.live_only, "archive_only": self.archive_only,
            "changed_bytes": self.changed_bytes, "mode_or_symlink": self.mode_or_symlink,
        })
    }

    fn summary(&self) -> String {
        format!(
            "live-only {}, archive-only {}, changed bytes {}, mode/symlink {}",
            self.live_only, self.archive_only, self.changed_bytes, self.mode_or_symlink
        )
    }
}

#[derive(Debug, Default)]
struct DiffReport {
    lines: Vec<String>,
    counts: DiffCounts,
}

struct Tree {
    commit: String,
    files: usize,
    differing: Vec<String>,
    category: Option<&'static str>,
    error: Option<String>,
    counts: DiffCounts,
    held: Option<Held>,
    held_error: Option<String>,
}

struct Held {
    commit: String,
    lag_commits: u64,
    lag_hours: i64,
    files: usize,
    differing: Vec<String>,
    counts: DiffCounts,
}

impl Tree {
    fn live_ok(&self) -> bool {
        self.error.is_none() && self.differing.is_empty()
    }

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

    fn compared(commit: String, files: usize, report: DiffReport) -> Self {
        let category = (!report.lines.is_empty()).then_some(CATEGORY_TREE_MISMATCH);
        Self {
            commit,
            files,
            differing: report.lines,
            category,
            error: None,
            counts: report.counts,
            held: None,
            held_error: None,
        }
    }

    fn mismatches(&self) -> usize {
        self.differing.len() + self.held.as_ref().map_or(0, |h| h.differing.len())
    }

    fn primary_category(&self) -> Option<&'static str> {
        self.category
            .or_else(|| {
                self.held_error
                    .as_ref()
                    .map(|_| CATEGORY_HELD_COVERAGE_FAILED)
            })
            .or_else(|| {
                self.held
                    .as_ref()
                    .is_some_and(|h| !h.differing.is_empty())
                    .then_some(CATEGORY_HELD_TREE_MISMATCH)
            })
    }

    fn json(&self) -> Value {
        let held = self.held.as_ref().map_or(Value::Null, |h| {
            json!({
                "commit": h.commit, "lag_commits": h.lag_commits, "lag_hours": h.lag_hours,
                "ok": self.held_error.is_none() && h.differing.is_empty(),
                "files": h.files, "differing": h.differing.iter().take(NAMED).collect::<Vec<_>>(),
                "counts": h.counts.json(),
            })
        });
        json!({
            "commit": self.commit, "category": self.category, "error": self.error,
            "held_error": self.held_error,
            "live": {
                "ok": self.live_ok(), "files": self.files,
                "differing": self.differing.iter().take(NAMED).collect::<Vec<_>>(),
                "counts": self.counts.json(),
            },
            "held": held,
        })
    }

    fn why(&self, which: &str) -> Option<String> {
        let mut why = Vec::new();
        if let Some(error) = &self.error {
            why.push(format!(
                "{which} [{}]: {error}",
                self.category.unwrap_or("unclassified")
            ));
        }
        if !self.differing.is_empty() {
            why.push(format!(
                "{which} {} [{CATEGORY_TREE_MISMATCH}]: {} path(s) differ — {}; the first: {}",
                short(&self.commit),
                self.differing.len(),
                self.counts.summary(),
                self.differing.first().map_or("", String::as_str),
            ));
        }
        if let Some(error) = &self.held_error {
            why.push(format!(
                "{which} {} [{CATEGORY_HELD_COVERAGE_FAILED}]: {error}",
                short(&self.commit)
            ));
        } else if let Some(h) = &self.held
            && !h.differing.is_empty()
        {
            why.push(format!(
                "{which} {} [{CATEGORY_HELD_TREE_MISMATCH}]: held {}: {} path(s) differ between git archive from the backup's mirror and from the live source — {}; the first: {}",
                short(&self.commit),
                short(&h.commit),
                h.differing.len(),
                h.counts.summary(),
                h.differing.first().map_or("", String::as_str),
            ));
        }
        (!why.is_empty()).then(|| why.join("; "))
    }

    fn held_said(&self) -> String {
        self.held.as_ref().map_or_else(
            || " (held: none)".to_string(),
            |h| {
                format!(
                    " (held {}, lag {} commit(s), {} h)",
                    short(&h.commit),
                    h.lag_commits,
                    h.lag_hours
                )
            },
        )
    }
}

fn cap_error(text: &str) -> String {
    text.chars().take(1000).collect()
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

pub(super) fn drill(
    store: &PostgresStore,
    settings: &Settings,
    parent: &Path,
    live: &Path,
) -> Result<i32, String> {
    println!(
        "restore-drill: --only controllers: each controller an open or active mission's gate names, current and previous, compared with git archive of its commit from the live source; read only ({} left out); and the newest commit of its history the newest bundle chain holds, restored (manifest.json and repos/* alone, decrypted in a pipe), compared with the live source's",
        LEFT_OUT.join(", ")
    );
    let started = Instant::now();
    let run = store.now_ms().map_err(|e| e.to_string())?;
    let listed = store
        .alert_mission_gates()
        .map_err(|e| format!("the missions' gates: {e}"))?;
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
        .filter(|n| n.sources.len() == 1)
        .flat_map(|n| n.sources.iter().cloned())
        .filter(|s| !s.is_empty())
        .collect();
    let (bundle, mirrors) = match restore_sources(store, settings, &sources, scratch.path()) {
        Ok(restored) => restored,
        Err((bundle, reason)) => {
            let reason = format!("the backup cannot be restored: {reason}");
            println!("restore-drill: FAILED: {reason}");
            scratch.remove()?;
            let record = json!({
                "type": TYPE, "ok": false,
                "reason": reason.chars().take(REASON_CHARS).collect::<String>(),
                "bundle": bundle.key, "bundle_event_id": bundle.event_id,
                "mismatches": 0, "duration_ms": elapsed_ms(started), "run": run,
                "failure_category": CATEGORY_BACKUP_RESTORE_UNAVAILABLE,
            });
            if let Err(e) = store.backup_record(&record) {
                eprintln!("spawn backup restore-drill: {TYPE} was not recorded: {e}");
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
    let drilled = Drilled {
        controllers: &controllers,
        scratch: scratch.path(),
        mirrors: &mirrors,
        bundle: &bundle,
        run,
        started,
    };
    let mut records = Vec::new();
    for (name, entry) in &named {
        let (record, said) = drill_one(&drilled, name, entry);
        if record["ok"].as_bool() == Some(true) {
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
        .filter(|r| r["ok"].as_bool() == Some(true))
        .count();
    let mut code = i32::from(passed != records.len());
    for record in &records {
        if let Err(e) = store.backup_record(record) {
            eprintln!(
                "spawn backup restore-drill: {TYPE} of {} was not recorded: {e}",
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

fn gate_of(gate: &Path, controllers: &Path, resolved: Option<&Path>) -> Gate {
    let first = gate
        .strip_prefix(controllers)
        .ok()
        .or_else(|| resolved.and_then(|r| gate.strip_prefix(r).ok()))
        .and_then(|rest| match rest.components().next() {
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
    if Path::new(&name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("prev"))
    {
        return Gate::Skipped(format!(
            "its gate {} is under {name}, the previous controller, not a current one",
            gate.display()
        ));
    }
    if name.starts_with('.') {
        return Gate::Skipped(format!(
            "its gate {} is under {name}, controller-internal metadata (for example .pins/), not a controller",
            gate.display()
        ));
    }
    let built = match fs::symlink_metadata(controllers.join(&name)) {
        Ok(m) => !m.file_type().is_symlink() && m.is_dir(),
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

fn is_built_name(name: &str) -> bool {
    let mut rest = name;
    if let Some((head, suffix)) = rest.rsplit_once(".g")
        && !suffix.is_empty()
        && suffix != "0"
        && suffix.bytes().all(|b| b.is_ascii_digit())
    {
        rest = head;
    }
    if let Some((head, tail)) = rest.rsplit_once('-')
        && tail.len() == 8
        && tail.bytes().all(|b| b.is_ascii_hexdigit())
    {
        rest = head;
    }
    rest.rsplit_once('-').is_some_and(|(stem, commit)| {
        !stem.is_empty() && commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

struct Drilled<'a> {
    controllers: &'a Path,
    scratch: &'a Path,
    mirrors: &'a Mirrors,
    bundle: &'a Bundle,
    run: i64,
    started: Instant,
}

fn drill_one(drilled: &Drilled<'_>, name: &str, named: &Named) -> (Value, String) {
    let link = drilled.controllers.join(name);
    let source = if named.sources.len() == 1 {
        named.sources.iter().next().cloned().unwrap_or_default()
    } else {
        String::new()
    };
    let (current, prev, reason) = if named.sources.len() != 1 {
        let joined = named
            .sources
            .iter()
            .map(|s| format!("{s:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        let r = format!(
            "its missions name {} sources, not one: {joined}",
            named.sources.len()
        );
        (
            Tree::unread("", CATEGORY_SOURCE_CONFIGURATION, &r),
            None,
            Some(r),
        )
    } else if source.is_empty() {
        let r = "its missions name no source".to_string();
        (
            Tree::unread("", CATEGORY_SOURCE_CONFIGURATION, &r),
            None,
            Some(r),
        )
    } else if fs::symlink_metadata(&link).is_err() {
        let r = format!("{} is not there", link.display());
        (
            Tree::unread("", CATEGORY_CONTROLLER_UNREADABLE, &r),
            None,
            Some(r),
        )
    } else {
        let mirror = match drilled.mirrors.get(&source) {
            Some(Ok(m)) => Ok(m.as_path()),
            Some(Err(e)) => Err(e.as_str()),
            None => Err("it was not restored"),
        };
        let current = drill_tree(
            &link,
            &source,
            mirror,
            &drilled.scratch.join(format!("{name}.current")),
        );
        let prev_link = drilled.controllers.join(format!("{name}.prev"));
        let prev = fs::symlink_metadata(&prev_link).is_ok().then(|| {
            drill_tree(
                &prev_link,
                &source,
                mirror,
                &drilled.scratch.join(format!("{name}.prev")),
            )
        });
        let reasons: Vec<String> = [
            current.why("current"),
            prev.as_ref().and_then(|p| p.why("prev")),
        ]
        .into_iter()
        .flatten()
        .collect();
        (
            current,
            prev,
            (!reasons.is_empty()).then(|| reasons.join("; ")),
        )
    };
    let mismatches = current.mismatches() + prev.as_ref().map_or(0, Tree::mismatches);
    let said = format!(
        "current {}{}{}",
        current.commit,
        current.held_said(),
        prev.as_ref().map_or_else(String::new, |p| format!(
            ", prev {}{}",
            p.commit,
            p.held_said()
        ))
    );
    let reason = reason.map_or_else(String::new, |r| {
        format!("{name}: {r}").chars().take(REASON_CHARS).collect()
    });
    let failure_category = current
        .primary_category()
        .or_else(|| prev.as_ref().and_then(Tree::primary_category));
    let record = json!({
        "type": TYPE, "ok": reason.is_empty(), "reason": reason,
        "bundle": drilled.bundle.key, "bundle_event_id": drilled.bundle.event_id,
        "mismatches": mismatches, "duration_ms": elapsed_ms(drilled.started),
        "run": drilled.run, "controller": name, "missions": named.missions,
        "source": source, "failure_category": failure_category,
        "current": current.json(), "prev": prev.as_ref().map_or(Value::Null, Tree::json),
        "left_out": LEFT_OUT,
    });
    (record, said)
}

fn drill_tree(link: &Path, source: &str, mirror: Result<&Path, &str>, into: &Path) -> Tree {
    let dir = match link.canonicalize() {
        Ok(d) => d,
        Err(e) => {
            return Tree::unread(
                "",
                CATEGORY_CONTROLLER_UNREADABLE,
                &format!("{}: {e}", link.display()),
            );
        }
    };
    let _held = match File::open(&dir) {
        Ok(h) => h,
        Err(e) => {
            return Tree::unread(
                "",
                CATEGORY_CONTROLLER_UNREADABLE,
                &format!("{}: {e}", dir.display()),
            );
        }
    };
    let commit = match fs::read_to_string(dir.join(".controller")) {
        Ok(t) => t.trim().to_string(),
        Err(e) => {
            return Tree::unread(
                "",
                CATEGORY_CONTROLLER_UNREADABLE,
                &format!("{}/.controller: {e}", dir.display()),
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
    let mut tree = match archive(source, &commit, into) {
        Ok(()) => match (entries(&dir), entries(into)) {
            (Ok(live), Ok(archived)) => {
                Tree::compared(commit, live.len(), compare_trees(&live, &archived, true))
            }
            (Err(e), _) | (_, Err(e)) => Tree::unread(&commit, CATEGORY_CONTROLLER_UNREADABLE, &e),
        },
        Err(e) => Tree::unread(
            &commit,
            archive_failure_category(e.status, &e.stderr),
            &e.message,
        ),
    };
    match mirror {
        Ok(m) => match held(source, m, &tree.commit, into) {
            Ok(h) => tree.held = Some(h),
            Err(Unheld::None(why)) => tree.held_error = Some(cap_error(&why)),
            Err(Unheld::Failed(h, why)) => {
                tree.held = Some(*h);
                tree.held_error = Some(cap_error(&why));
            }
        },
        Err(e) => {
            tree.held_error = Some(cap_error(&format!(
                "the backup holds no commit of its history: {e}"
            )));
        }
    }
    tree
}

enum Unheld {
    None(String),
    Failed(Box<Held>, String),
}

fn git_c_run(source: &str, args: &[&str], what: &str) -> Result<String, Unheld> {
    let mut cmd = git();
    cmd.arg("-C").arg(source).args(args);
    run_git(cmd, what).map_err(Unheld::None)
}

fn held(source: &str, mirror: &Path, commit: &str, into: &Path) -> Result<Held, Unheld> {
    let listed = git_dir_run(
        mirror,
        &["rev-list", "--all"],
        "git rev-list --all (the restored mirror)",
    )
    .map_err(Unheld::None)?;
    let holds: BTreeSet<&str> = listed.lines().collect();
    let history = git_c_run(
        source,
        &["rev-list", "--topo-order", commit],
        "git rev-list --topo-order (the live source)",
    )?;
    let Some(x) = history.lines().find(|l| holds.contains(l)) else {
        return Err(Unheld::None(
            "the backup holds no commit of its history".into(),
        ));
    };
    let range = format!("{x}..{commit}");
    let lag_commits = git_c_run(
        source,
        &["rev-list", "--count", &range],
        "git rev-list --count",
    )?
    .trim()
    .parse::<u64>()
    .map_err(|e| Unheld::None(format!("git rev-list --count: {e}")))?;
    let times: Vec<i64> = git_c_run(
        source,
        &["show", "-s", "--format=%ct", commit, x],
        "git show --format=%ct",
    )?
    .lines()
    .filter_map(|l| l.trim().parse().ok())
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
    let mirror_text = mirror.display().to_string();
    let fail = |h: Held, e: &dyn std::fmt::Display| {
        Unheld::Failed(Box::new(h), format!("held {}: {e}", short(x)))
    };
    if let Err(e) = archive(&mirror_text, x, &from_mirror) {
        return Err(fail(held, &e));
    }
    if let Err(e) = archive(source, x, &from_source) {
        return Err(fail(held, &e));
    }
    match (entries(&from_source), entries(&from_mirror)) {
        (Ok(live), Ok(backup)) => {
            let report = compare_trees(&live, &backup, false);
            held.files = backup.len();
            held.counts = report.counts;
            held.differing = report.lines;
            Ok(held)
        }
        (Err(e), _) | (_, Err(e)) => Err(fail(held, &e)),
    }
}

#[derive(Debug)]
struct ArchiveError {
    status: Option<i32>,
    message: String,
    stderr: String,
}

impl ArchiveError {
    fn msg(message: String) -> Self {
        Self {
            status: None,
            message,
            stderr: String::new(),
        }
    }
}

impl std::fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

fn archive_failure_category(status: Option<i32>, stderr: &str) -> &'static str {
    if status == Some(128)
        && (stderr.contains("not a tree object") || stderr.contains("not a valid object name"))
    {
        CATEGORY_SOURCE_MISSING_COMMIT
    } else {
        CATEGORY_SOURCE_REPO_UNREADABLE
    }
}

fn archive(source: &str, commit: &str, into: &Path) -> Result<(), ArchiveError> {
    let what = format!("git archive {commit} from {source}");
    fs::create_dir(into).map_err(|e| ArchiveError::msg(format!("{}: {e}", into.display())))?;
    let mut archiver = git()
        .arg("-C")
        .arg(source)
        .args(["archive", "--format=tar", commit])
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ArchiveError::msg(format!("{what}: {e}")))?;
    let stream = archiver
        .stdout
        .take()
        .ok_or_else(|| ArchiveError::msg(format!("{what}: no output")))?;
    let tar = std::process::Command::new("tar")
        .args(["-x", "-p", "-f", "-", "-C"])
        .arg(into)
        .stdin(stream)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| ArchiveError::msg(format!("tar -x: {e}")))?;
    let git_out = archiver
        .wait_with_output()
        .map_err(|e| ArchiveError::msg(format!("{what}: {e}")))?;
    if !git_out.status.success() {
        let stderr = String::from_utf8_lossy(&git_out.stderr).trim().to_string();
        return Err(ArchiveError {
            status: git_out.status.code(),
            message: format!("{what}: {stderr}"),
            stderr,
        });
    }
    if !tar.status.success() {
        return Err(ArchiveError::msg(format!(
            "{what}: tar -x: {}",
            String::from_utf8_lossy(&tar.stderr).trim()
        )));
    }
    Ok(())
}

fn left_out(path: &str) -> bool {
    LEFT_OUT
        .iter()
        .any(|l| path == *l || path.strip_prefix(l).is_some_and(|r| r.starts_with('/')))
}

fn harness_overlay(path: &str) -> bool {
    HARNESS_OVERLAY_PATHS
        .iter()
        .any(|h| path == *h || path.strip_prefix(h).is_some_and(|r| r.starts_with('/')))
}

const STRICT_GENERATED: [(&str, bool); 4] = [
    (".controller-slots", false),
    (GATE_SLOTS[0], true),
    (GATE_SLOTS[1], true),
    (GATE_SLOTS[2], true),
];

fn entries(root: &Path) -> Result<BTreeMap<String, Entry>, String> {
    let (mut found, mut pending) = (BTreeMap::new(), vec![(root.to_path_buf(), String::new())]);
    while let Some((dir, prefix)) = pending.pop() {
        for item in fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let item = item.map_err(|e| format!("{}: {e}", dir.display()))?;
            let name = item.file_name();
            let name = name.to_string_lossy();
            let relative = if prefix.is_empty() {
                name.to_string()
            } else {
                format!("{prefix}/{name}")
            };
            let path = item.path();
            let strict = STRICT_GENERATED
                .iter()
                .find_map(|&(p, r)| (p == relative).then_some(r));
            let compare = strict.is_some_and(|req| {
                fs::symlink_metadata(&path)
                    .is_ok_and(|m| !(m.file_type().is_file() && (!req || executable(&m))))
            });
            if left_out(&relative) && !compare {
                continue;
            }
            let meta =
                fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let kind = meta.file_type();
            if kind.is_dir() {
                if strict.is_some() {
                    found.insert(relative.clone(), Entry::Other);
                }
                pending.push((path, relative));
                continue;
            }
            let entry = if kind.is_symlink() {
                Entry::Link(fs::read_link(&path).map_err(|e| format!("{}: {e}", path.display()))?)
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

fn executable(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

fn compare_trees(
    live: &BTreeMap<String, Entry>,
    archived: &BTreeMap<String, Entry>,
    ignore_live_harness_overlay: bool,
) -> DiffReport {
    let paths: BTreeSet<&String> = live.keys().chain(archived.keys()).collect();
    let mut report = DiffReport::default();
    for path in paths {
        let how = match (live.get(path), archived.get(path)) {
            (Some(_), None) => {
                if ignore_live_harness_overlay && harness_overlay(path) {
                    continue;
                }
                report.counts.live_only += 1;
                "not in the commit".to_string()
            }
            (None, Some(_)) => {
                report.counts.archive_only += 1;
                "not in the live tree".to_string()
            }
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
                let mut parts = Vec::new();
                if s1 != s2 {
                    report.counts.changed_bytes += 1;
                    parts.push("other bytes");
                }
                if x1 != x2 {
                    report.counts.mode_or_symlink += 1;
                    parts.push("the executable bit differs");
                }
                parts.join(", ")
            }
            (Some(Entry::Link(_)), Some(Entry::Link(_))) => {
                report.counts.mode_or_symlink += 1;
                "the symlink's target differs".to_string()
            }
            (Some(Entry::File { .. }), Some(Entry::Link(_))) => {
                report.counts.mode_or_symlink += 1;
                "a file live, a symlink in the commit".to_string()
            }
            (Some(Entry::Link(_)), Some(Entry::File { .. })) => {
                report.counts.mode_or_symlink += 1;
                "a symlink live, a file in the commit".to_string()
            }
            _ => {
                report.counts.mode_or_symlink += 1;
                "neither a file nor a symlink".to_string()
            }
        };
        report.lines.push(format!("{path}: {how}"));
    }
    report
}

#[cfg(test)]
fn differences(live: &BTreeMap<String, Entry>, archived: &BTreeMap<String, Entry>) -> Vec<String> {
    compare_trees(live, archived, false).lines
}

#[cfg(test)]
mod tests {
    use super::{Entry, GATE_SLOTS, LEFT_OUT, differences, entries, is_built_name, left_out};
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};

    fn write(root: &Path, path: &str, text: &str, mode: u32) {
        let f = root.join(path);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(&f, text).unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn drill_base(slug: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "spawn-ctrl-{slug}-{}-{}",
            std::process::id(),
            super::super::super::random_hex(4).unwrap()
        ));
        fs::create_dir_all(&base).unwrap();
        base
    }

    fn git_fixture(base: &Path, files: &[(&str, &str, u32)]) -> (PathBuf, PathBuf, String) {
        let source = base.join("source");
        fs::create_dir_all(&source).unwrap();
        for (p, t, m) in files {
            write(&source, p, t, *m);
        }
        let sd = source.display().to_string();
        for args in [
            vec!["-C", &sd, "init", "-q"],
            vec![
                "-C",
                &sd,
                "config",
                "user.email",
                "spawn-test@example.invalid",
            ],
            vec!["-C", &sd, "config", "user.name", "spawn test"],
            vec!["-C", &sd, "add", "-A"],
            vec!["-C", &sd, "commit", "-q", "-m", "fixture"],
        ] {
            crate::sources::test_git(&args).unwrap();
        }
        let commit = crate::sources::test_git(&["-C", &sd, "rev-parse", "HEAD"]).unwrap();
        let mirror = base.join("mirror.git");
        crate::sources::test_git(&["clone", "-q", "--bare", &sd, &mirror.display().to_string()])
            .unwrap();
        (source, mirror, commit)
    }

    fn live_ctrl(base: &Path, stamp: &str, files: &[(&str, &str, u32)]) -> PathBuf {
        let c = base.join("controllers/spawn");
        for (p, t, m) in files {
            write(&c, p, t, *m);
        }
        write(&c, ".controller", &format!("{stamp}\n"), 0o644);
        c
    }

    #[test]
    fn tree_compare_pins_built_name_and_gate_slot_allowlist_contract() {
        let base = drill_base("slots");

        // .pins metadata dir skipped, normal controller symlink recognized
        let ctrls = base.join("controllers");
        let pins = ctrls.join(".pins");
        fs::create_dir_all(&pins).unwrap();
        write(
            &pins,
            "spawn-0123456789abcdef0123456789abcdef01234567.12345",
            "",
            0o644,
        );
        assert!(
            matches!(super::gate_of(&pins.join("spawn-0123456789abcdef0123456789abcdef01234567.12345/bin/spawn-gate"), &ctrls, None), super::Gate::Skipped(ref w) if w.contains(".pins") || w.contains("metadata"))
        );
        assert!(!is_built_name(".pins"));
        symlink(
            "spawn-0123456789abcdef0123456789abcdef01234567",
            ctrls.join("spawn"),
        )
        .unwrap();
        assert!(
            matches!(super::gate_of(&ctrls.join("spawn/bin/spawn-gate"), &ctrls, None), super::Gate::Controller(ref n) if n == "spawn")
        );

        // LEFT_OUT / GATE_SLOTS order + is_built_name suffixes
        assert_eq!((GATE_SLOTS.len(), LEFT_OUT.len()), (3, 7));
        assert_eq!(
            &LEFT_OUT[..4],
            [
                ".controller",
                ".deps",
                ".controller-slots",
                "web/node_modules"
            ]
        );
        assert_eq!(&LEFT_OUT[4..7], GATE_SLOTS.as_slice());
        for s in GATE_SLOTS {
            assert!(left_out(s) && left_out(&format!("{s}/inner")));
        }
        assert!(
            !left_out("bin/spawn-gate-extra")
                && left_out(".controller-slots/x")
                && !left_out(".controller-slots-extra")
        );

        let commit = "3baa81022a6393267f1900e61cb67d880f9b5fdb";
        for good in [
            format!("spawn-{commit}"),
            format!("spawn-{commit}-ed15b14e"),
            format!("spawn-{commit}-ed15b14e.g2"),
            format!("supply-pa-{commit}-ab12cd34.g12"),
            format!("spawn-{commit}.g2"),
            format!("foo.g2-{commit}"),
        ] {
            assert!(is_built_name(&good), "{good}");
        }
        for bad in [
            "spawn-short",
            "spawn-3baa8102",
            &format!("spawn-{}", "z".repeat(40)),
            &format!("spawn-{commit}-ed15b14"),
            &format!("spawn-{commit}-ed15b14ex"),
            &format!("spawn-{commit}-ed15b14e.g0"),
            "spawn-",
            "",
        ] {
            assert!(!is_built_name(bad), "{bad}");
        }
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn tree_compare_and_gate_slot_allowlist_contract() {
        let base = drill_base("tree-cmp");
        // Tree comparison: equal (ignoring .controller/.deps/web/node_modules) then all 6 diff kinds
        let (live, arch) = (base.join("live"), base.join("arch"));
        for root in [&live, &arch] {
            write(root, "README.md", "readme\n", 0o644);
            write(root, "rsi/scenarios/001.sh", "#!/bin/sh\n", 0o755);
            write(root, "a/same.txt", "same\n", 0o644);
            symlink("README.md", root.join("LINK")).unwrap();
            symlink("README.md", root.join("kind")).unwrap();
        }
        write(&live, ".controller", "abc\n", 0o644);
        write(&live, ".deps", "0\n", 0o644);
        write(&live, "web/node_modules/x/index.js", "x\n", 0o644);
        assert!(differences(&entries(&live).unwrap(), &entries(&arch).unwrap()).is_empty());

        write(&live, "README.md", "changed\n", 0o644);
        fs::set_permissions(
            live.join("rsi/scenarios/001.sh"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        fs::remove_file(live.join("LINK")).unwrap();
        symlink("rsi", live.join("LINK")).unwrap();
        fs::remove_file(live.join("a/same.txt")).unwrap();
        write(&live, "b/extra.txt", "extra\n", 0o644);
        fs::remove_file(live.join("kind")).unwrap();
        write(&live, "kind", "readme\n", 0o644);
        assert_eq!(
            differences(&entries(&live).unwrap(), &entries(&arch).unwrap()),
            [
                "LINK: the symlink's target differs",
                "README.md: other bytes",
                "a/same.txt: not in the live tree",
                "b/extra.txt: not in the commit",
                "kind: a file live, a symlink in the commit",
                "rsi/scenarios/001.sh: the executable bit differs",
            ]
        );

        // Strict gate-slot allowlist across all 3 GATE_SLOTS: 0755 regular allowed, symlink/0644/dir drift
        let (gl, ga) = (base.join("gl"), base.join("ga"));
        write(&gl, "README.md", "r\n", 0o644);
        write(&ga, "README.md", "r\n", 0o644);
        let ga_e = entries(&ga).unwrap();
        for slot in GATE_SLOTS {
            write(&gl, slot, "#!/bin/sh\n", 0o755);
        }
        let gl_all = entries(&gl).unwrap();
        assert!(
            GATE_SLOTS.iter().all(|s| !gl_all.contains_key(*s))
                && differences(&gl_all, &ga_e).is_empty()
        );

        for slot in GATE_SLOTS {
            fs::remove_file(gl.join(slot)).unwrap();
            symlink("../../etc/hosts", gl.join(slot)).unwrap();
            assert!(
                differences(&entries(&gl).unwrap(), &ga_e)
                    .iter()
                    .any(|l| l == &format!("{slot}: not in the commit"))
            );
            fs::remove_file(gl.join(slot)).unwrap();
            write(&gl, slot, "#!/bin/sh\n", 0o644);
            assert!(matches!(
                entries(&gl).unwrap().get(slot),
                Some(Entry::File {
                    executable: false,
                    ..
                })
            ));
            fs::remove_file(gl.join(slot)).unwrap();
            write(&gl, &format!("{slot}/inner"), "x\n", 0o644);
            let e = entries(&gl).unwrap();
            assert!(
                matches!(e.get(slot), Some(Entry::Other))
                    && !e.contains_key(&format!("{slot}/inner"))
            );
            fs::remove_dir_all(gl.join(slot)).unwrap();
            write(&gl, slot, "#!/bin/sh\n", 0o755);
        }
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn drill_tree_git_archive_slots_and_classification_contract() {
        let base = drill_base("drill-tree");
        let (source, mirror, commit) = git_fixture(
            &base,
            &[
                ("README.md", "readme\n", 0o644),
                ("tool.sh", "#!/bin/sh\necho ok\n", 0o755),
                ("same.txt", "same\n", 0o644),
                ("gone.txt", "absent\n", 0o644),
            ],
        );
        let src_s = source.display().to_string();

        // 1. .controller-slots regular passes; symlink & dir drift
        let cs_base = base.join("cs");
        let c1 = live_ctrl(
            &cs_base,
            &commit,
            &[
                ("README.md", "readme\n", 0o644),
                ("tool.sh", "#!/bin/sh\necho ok\n", 0o755),
                ("same.txt", "same\n", 0o644),
                ("gone.txt", "absent\n", 0o644),
            ],
        );
        write(
            &c1,
            ".controller-slots",
            &format!("spawn-controller-slots-v1\n{commit}\n"),
            0o444,
        );
        let ok = super::drill_tree(&c1, &src_s, Ok(mirror.as_path()), &base.join("cs-ok"));
        assert!(ok.live_ok() && ok.category.is_none() && ok.counts == super::DiffCounts::default());
        fs::remove_file(c1.join(".controller-slots")).unwrap();
        symlink("../../../../etc/hosts", c1.join(".controller-slots")).unwrap();
        let sym = super::drill_tree(&c1, &src_s, Ok(mirror.as_path()), &base.join("cs-sym"));
        assert_eq!(
            (sym.category, sym.differing.as_slice()),
            (
                Some(super::CATEGORY_TREE_MISMATCH),
                [".controller-slots: not in the commit".to_string()].as_slice()
            )
        );
        fs::remove_file(c1.join(".controller-slots")).unwrap();
        write(&c1, ".controller-slots/inner", "x\n", 0o644);
        assert!(
            !entries(&c1)
                .unwrap()
                .contains_key(".controller-slots/inner")
        );
        assert_eq!(
            super::drill_tree(&c1, &src_s, Ok(mirror.as_path()), &base.join("cs-dir")).category,
            Some(super::CATEGORY_TREE_MISMATCH)
        );

        // 2. Four diff facets while keeping HELD green
        let c2 = live_ctrl(
            &base.join("facets"),
            &commit,
            &[
                ("README.md", "changed\n", 0o644),
                ("tool.sh", "#!/bin/sh\necho ok\n", 0o644),
                ("same.txt", "same\n", 0o644),
                ("extra-live.txt", "extra\n", 0o644),
            ],
        );
        let t_facets =
            super::drill_tree(&c2, &src_s, Ok(mirror.as_path()), &base.join("into-facets"));
        let j = t_facets.json();
        assert_eq!(
            (
                &j["live"]["ok"],
                &j["category"],
                &j["held"]["ok"],
                &j["held"]["lag_commits"]
            ),
            (
                &serde_json::json!(false),
                &serde_json::json!("tree_mismatch"),
                &serde_json::json!(true),
                &serde_json::json!(0)
            )
        );
        for k in [
            "live_only",
            "archive_only",
            "changed_bytes",
            "mode_or_symlink",
        ] {
            assert_eq!(j["live"]["counts"][k], serde_json::json!(1));
        }
        let why = t_facets.why("current").unwrap();
        assert!(
            why.contains("tree_mismatch")
                && why.contains("live-only 1")
                && why.contains("archive-only 1")
                && why.contains("changed bytes 1")
                && why.contains("mode/symlink 1")
                && !why.contains("of 4 live paths differ")
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn drill_tree_ignores_untracked_harness_overlay_but_compares_tracked_contract() {
        let base = drill_base("harness-overlay");
        let (source, mirror, commit) = git_fixture(
            &base,
            &[
                ("README.md", "readme\n", 0o644),
                ("docs/notes.md", "notes\n", 0o644),
            ],
        );
        let src_s = source.display().to_string();

        // (a) External controller: controller.sh overlays the gate harness into
        // paths absent from the commit; those live-only entries are not drift.
        let c_ext = live_ctrl(
            &base.join("ext"),
            &commit,
            &[
                ("README.md", "readme\n", 0o644),
                ("docs/notes.md", "notes\n", 0o644),
                ("deploy/gate-env.sh", "overlaid\n", 0o755),
                ("deploy/gate/helper.sh", "#!/bin/sh\n", 0o755),
                ("scripts/rsi/gate.sh", "#!/bin/sh\n", 0o755),
                ("scripts/rsi/templates/check.sh", "#!/bin/sh\n", 0o755),
                ("scripts/disk.sh", "DISK=1\n", 0o644),
                ("scripts/stage.sh", "STAGE=1\n", 0o644),
                ("scripts/pg-url.sh", "PG=1\n", 0o644),
                ("scripts/oge-runtime/run.sh", "#!/bin/sh\n", 0o755),
            ],
        );
        let t_ext = super::drill_tree(&c_ext, &src_s, Ok(mirror.as_path()), &base.join("into-ext"));
        assert!(
            t_ext.live_ok()
                && t_ext.category.is_none()
                && t_ext.counts == super::DiffCounts::default(),
            "unexpected external diff: {:?}",
            t_ext.differing
        );
        assert!(
            super::harness_overlay("scripts/rsi")
                && super::harness_overlay("scripts/rsi/gate.sh")
                && super::harness_overlay("scripts/oge-runtime")
                && super::harness_overlay("scripts/oge-runtime/run.sh")
                && super::harness_overlay("deploy/gate-env.sh")
                && !super::harness_overlay("scripts/rsi2/gate.sh")
                && !super::harness_overlay("scripts/disk.sh.bak")
        );

        // (b) A repo that tracks deploy/gate-env.sh is still compared byte-for-byte.
        let (source_t, mirror_t, commit_t) = git_fixture(
            &base.join("tracked"),
            &[
                ("README.md", "readme\n", 0o644),
                ("deploy/gate-env.sh", "tracked-v1\n", 0o644),
            ],
        );
        let c_tracked = live_ctrl(
            &base.join("tracked-live"),
            &commit_t,
            &[
                ("README.md", "readme\n", 0o644),
                ("deploy/gate-env.sh", "tracked-v2\n", 0o644),
                ("scripts/rsi/gate.sh", "#!/bin/sh\n", 0o755),
            ],
        );
        let t_tracked = super::drill_tree(
            &c_tracked,
            &source_t.display().to_string(),
            Ok(mirror_t.as_path()),
            &base.join("into-tracked"),
        );
        assert_eq!(
            (
                t_tracked.category,
                t_tracked.counts.changed_bytes,
                t_tracked.counts.live_only
            ),
            (Some(super::CATEGORY_TREE_MISMATCH), 1, 0)
        );
        assert_eq!(
            t_tracked.differing,
            [String::from("deploy/gate-env.sh: other bytes")]
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn drill_tree_missing_commit_and_unreadable_source_contract() {
        let base = drill_base("drill-tree-err");
        let (source, mirror, _) = git_fixture(&base, &[("README.md", "readme\n", 0o644)]);
        let src_s = source.display().to_string();

        // 3. Missing stamped commit still runs HELD
        let missing = "b".repeat(40);
        let c3 = live_ctrl(
            &base.join("miss"),
            &missing,
            &[("README.md", "readme\n", 0o644)],
        );
        let t_miss = super::drill_tree(&c3, &src_s, Ok(mirror.as_path()), &base.join("into-miss"));
        let jm = t_miss.json();
        assert_eq!(jm["category"], serde_json::json!("source_missing_commit"));
        assert!(jm["held_error"].is_string() || jm["held"].is_object());
        assert!(
            t_miss
                .why("current")
                .unwrap()
                .contains("source_missing_commit")
        );

        // 4. Unreadable source repo & stderr-only classification (tricky path containing "not a tree object")
        let tricky = base.join("not a tree object");
        fs::create_dir_all(&tricky).unwrap();
        let stamp = "d".repeat(40);
        let err = super::archive(
            &tricky.display().to_string(),
            &stamp,
            &base.join("into-arch"),
        )
        .unwrap_err();
        assert_eq!(
            (
                err.status,
                super::archive_failure_category(err.status, &err.stderr),
                super::archive_failure_category(err.status, &err.message)
            ),
            (
                Some(128),
                super::CATEGORY_SOURCE_REPO_UNREADABLE,
                super::CATEGORY_SOURCE_MISSING_COMMIT
            )
        );
        let c4 = live_ctrl(
            &base.join("unr"),
            &stamp,
            &[("README.md", "readme\n", 0o644)],
        );
        let ju = super::drill_tree(
            &c4,
            &tricky.display().to_string(),
            Err("not restored"),
            &base.join("into-unr"),
        )
        .json();
        assert_eq!(
            ju["category"],
            serde_json::json!(super::CATEGORY_SOURCE_REPO_UNREADABLE)
        );
        assert!(
            ju["held_error"].is_string()
                && ju["error"]
                    .as_str()
                    .unwrap_or("")
                    .contains("not a tree object")
        );
        fs::remove_dir_all(&base).unwrap();
    }
}
