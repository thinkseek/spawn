//! Step 0 of an integrator pass: owner push requests (`spawn mission push`), gated/urgent
//! owner landings, withdrawal, and candidate `web/node_modules` safety checks.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use spawn_postgres::PostgresStore;

use super::{
    Mission, TITLE_CHARS, commit_landing, cut, extend_json, gate_failure_log, git_has_commit,
    git_in, git_is_ancestor, git_merge_tree, push_lease, record, record_id, source_head,
    unlandable,
};
use crate::sources::{self, StrErr as _, lock_unpoison};

pub(crate) const WITHDRAWN: &str = "withdrawn by the owner";
pub(super) const INSTALL_ARGS: &[&str] = &[
    "install",
    "--frozen-lockfile",
    "--ignore-scripts",
    "--offline",
    "--ignore-pnpmfile",
    "--config.modules-dir=node_modules",
    "--config.virtual-store-dir=node_modules/.pnpm",
    "--config.manage-package-manager-versions=false",
    "--config.package-import-method=clone-or-copy",
    "--reporter=append-only",
];
pub(super) const NOT_IN_STORE: &str = "dependencies not in the store: the candidate's \
     web/pnpm-lock.yaml names packages the host's pnpm store does not hold, and an owner \
     judging installs offline; install the set with network (pnpm install in web/) and \
     request again";
pub(super) const WEB_CONFIG: &str =
    "the candidate's web/ holds pnpm configuration an owner judging does not install with";
const NOT_INSTALLED: &str = "the candidate's web dependencies could not be installed";
const WORKSPACE_KEY: &str = "minimumReleaseAgeExclude";
const PACKAGE_FIELDS: &[&str] = &[
    "name",
    "version",
    "private",
    "type",
    "description",
    "license",
    "scripts",
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "peerDependencies",
];
const DEPENDENCY_FIELDS: &[&str] = &[
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "peerDependencies",
];
const TARBALLS: &[&str] = &[".tgz", ".tar", ".tar.gz"];
const LOCK_SCHEMES: &[&str] = &[
    "file:",
    "link:",
    "portal:",
    "workspace:",
    "git:",
    "git+",
    "github:",
    "gitlab:",
    "bitbucket:",
    "http:",
    "https:",
    "npm:",
];

pub(crate) fn owner_ref(commit: &str) -> String {
    format!("refs/spawn-owner/{commit}")
}

pub(crate) use crate::sources::is_full_hash as full_hash;

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Request {
    #[serde(rename = "request")]
    pub(super) id: i64,
    pub(super) source: String,
    pub(super) commit: String,
    #[serde(default)]
    pub(super) gated: bool,
    #[serde(default)]
    pub(super) urgent: bool,
    #[serde(default)]
    pub(super) reason: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Applied { from: String, to: String },
    Refused(String),
    Waits(String),
    Judge,
}

pub(super) fn pending(store: &PostgresStore) -> Result<Vec<Request>, String> {
    serde_json::from_value(store.source_pushes_pending().se()?)
        .map_err(|e| format!("pending owner landings: {e}"))
}

pub(super) fn pending_by_source(store: &PostgresStore) -> Result<HashMap<String, i64>, String> {
    let mut held = HashMap::new();
    for request in pending(store)? {
        held.entry(request.source).or_insert(request.id);
    }
    Ok(held)
}

#[derive(Debug, Default)]
pub(super) struct Kept {
    pub(super) said: HashSet<i64>,
    pub(super) backoff: Arc<Mutex<HashMap<i64, (u32, Instant)>>>,
}

pub(super) fn apply_pending(
    store: &PostgresStore,
    moved: &mut Vec<(String, String)>,
    busy: &HashSet<String>,
    kept: &mut Kept,
    judge: &mut Vec<Request>,
    urgent: &mut Vec<Request>,
) -> Result<HashMap<String, i64>, String> {
    let requests = pending(store)?;
    kept.said.retain(|id| requests.iter().any(|r| r.id == *id));
    if let Ok(mut backoff) = kept.backoff.lock() {
        backoff.retain(|id, _| requests.iter().any(|r| r.id == *id));
    }
    if requests.is_empty() {
        return Ok(HashMap::new());
    }
    let mut stuck = HashSet::new();
    for request in &requests {
        if stuck.contains(&request.source) {
            continue;
        }
        let said = format!(
            "integrate: the owner's landing of {} on {} (request {})",
            request.commit, request.source, request.id
        );
        if busy.contains(&request.source) {
            if request.urgent {
                urgent.push(request.clone());
            }
            if kept.said.insert(request.id) {
                println!("{said} waits for the judging in flight on its source");
            }
            stuck.insert(request.source.clone());
            continue;
        }
        let backing_off = kept
            .backoff
            .lock()
            .ok()
            .and_then(|b| b.get(&request.id).copied())
            .filter(|(_, until)| *until > Instant::now());
        if let Some((faults, until)) = backing_off {
            if kept.said.insert(request.id) {
                println!(
                    "{said} is judged again in {} s (its owner judging found no verdict, {faults} \
                     in a row)",
                    until.saturating_duration_since(Instant::now()).as_secs()
                );
            }
            stuck.insert(request.source.clone());
            continue;
        }
        match apply(store, request) {
            Ok(Outcome::Judge) => {
                kept.said.remove(&request.id);
                judge.push(request.clone());
                stuck.insert(request.source.clone());
            }
            Ok(Outcome::Applied { from, to }) => {
                println!("{said}: main {from} -> {to}");
                if from != to {
                    moved.push((request.source.clone(), to));
                }
            }
            Ok(Outcome::Refused(reason)) => println!("{said}: refused: {reason}"),
            Ok(Outcome::Waits(why)) => {
                println!("{said} waits: {why}");
                stuck.insert(request.source.clone());
            }
            Err(error) => {
                eprintln!("{said}: {error}; applied again next pass");
                stuck.insert(request.source.clone());
            }
        }
    }
    pending_by_source(store)
}

pub(super) fn contains(source: &str, ancestor: &str, commit: &str) -> bool {
    git_is_ancestor(source, ancestor, commit)
}

pub(super) fn apply(store: &PostgresStore, request: &Request) -> Result<Outcome, String> {
    let source = request.source.as_str();
    let refuse = |reason: String| refused_with(store, request, reason, &json!({}));
    if let Err(error) = sources::MissionSource::parse(source) {
        return refuse(error);
    }
    if let Some(reason) = unlandable(source) {
        return refuse(reason);
    }
    let commit = request.commit.as_str();
    if !full_hash(commit) {
        return refuse(format!("{commit:?} is not a full commit hash"));
    }
    let own = store.new_connection().se()?;
    let _hold = own.source_push_hold().se()?;
    if let Some(why) = ended(&own, request.id)? {
        return Ok(Outcome::Refused(why));
    }
    if !git_has_commit(source, commit) {
        return refuse(format!(
            "the commit {commit} is not in the source (`spawn mission push` puts it at {})",
            owner_ref(commit)
        ));
    }
    if let Some(why) = pre_rewrite(store, source, commit)? {
        return refuse(why);
    }
    let missions: Vec<Mission> = serde_json::from_value(store.gated_missions().se()?)
        .map_err(|e| format!("gated missions: {e}"))?;
    let on_source: Vec<&Mission> = missions
        .iter()
        .filter(|m| m.source.as_deref() == Some(source))
        .collect();
    let mut failed = String::new();
    for attempt in 0..2 {
        let (branch, main) = source_head(source)?;
        if attempt == 0
            && let Some(why) = unrecorded_landing(source, &main, &on_source)
        {
            return Ok(Outcome::Waits(why));
        }
        if contains(source, commit, &main) {
            return already_landed(store, request, source, &main, commit, &on_source);
        }
        if request.gated {
            return Ok(Outcome::Judge);
        }
        let new = if contains(source, &main, commit) {
            commit.to_string()
        } else {
            match owner_merge(source, &main, commit, request.id) {
                Ok(Some(merge)) => merge,
                Ok(None) => {
                    return refuse(format!(
                        "the commit {commit} conflicts with main at {main} (by main's merge \
                         rules): merge main into it and push again"
                    ));
                }
                Err(error) => return refuse(error),
            }
        };
        let pushed =
            match super::upstream::push_owner_to_graft(source, source, &branch, &main, &new) {
                Ok(pushed) => pushed,
                Err(error) => {
                    failed = format!("push owner landing to graft: {error}");
                    continue;
                }
            };
        let why = format!("spawn: the owner's landing (request {})", request.id);
        match git_in(source, &["update-ref", "-m", &why, &branch, &new, &main]) {
            Ok(_) => return moved_with(store, request, &main, &new, &json!({})),
            Err(error) if !pushed => failed = error,
            Err(error) => {
                match super::upstream::rollback_owner_to_graft(source, &branch, &new, &main) {
                    Ok(true) => {
                        failed = format!("{error} (rolled back the remote Graft branch to {main})");
                    }
                    Ok(false) => {
                        return refuse(format!(
                            "{error}; the owner landing reached Graft but remote rollback did not run"
                        ));
                    }
                    Err(rb) => {
                        return refuse(format!(
                            "{error}; the owner landing reached Graft at {new} and remote rollback to {main} failed: {rb}"
                        ));
                    }
                }
            }
        }
    }
    refuse(format!(
        "main moved under the owner's landing twice; the compare-and-swap failed: {failed}"
    ))
}

pub(super) fn pre_rewrite(
    store: &PostgresStore,
    source: &str,
    commit: &str,
) -> Result<Option<String>, String> {
    if store.commit_map_size().se()? == 0 {
        return Ok(None);
    }
    if store.commit_map_entry(commit).se()? == Some(None) {
        return Ok(Some(format!(
            "the commit {commit} was dropped by the history rewrite: push it again from the \
             rewritten history"
        )));
    }
    let (_, main) = source_head(source)?;
    let olds = store.commit_map_olds().se()?;
    let listed = git_in(source, &["rev-list", commit, "--not", &main])?;
    let old: Vec<&str> = listed
        .lines()
        .map(str::trim)
        .filter(|l| olds.contains(&l.to_ascii_lowercase()))
        .collect();
    Ok(old.first().map(|first| {
        format!(
            "the commit {commit} would bring {} commit(s) from before the history rewrite onto \
             main (the first: {first}): rebase it onto the rewritten main and push it again",
            old.len()
        )
    }))
}

fn unrecorded_landing(source: &str, main: &str, on_source: &[&Mission]) -> Option<String> {
    on_source.iter().find_map(|mission| {
        let task = mission.landing()?;
        let candidate = task.candidate.as_deref()?;
        contains(source, candidate, main).then(|| {
            format!(
                "task {} of mission {} pushed its landing to main without its record yet; it is \
                 resolved first",
                task.id, mission.id
            )
        })
    })
}

pub(super) fn refused_with(
    store: &PostgresStore,
    request: &Request,
    reason: String,
    extra: &Value,
) -> Result<Outcome, String> {
    let mut refusal =
        json!({"type": "source.push_refused", "request": request.id, "reason": reason});
    extend_json(&mut refusal, extra);
    record(store, &refusal)?;
    Ok(Outcome::Refused(reason))
}

pub(super) fn ended(store: &PostgresStore, request: i64) -> Result<Option<String>, String> {
    Ok(store.source_push_outcome(request).se()?.map(|o| {
        o["reason"]
            .as_str()
            .map_or_else(|| "applied already".to_string(), str::to_string)
    }))
}

pub(crate) fn withdraw(store: &PostgresStore, request: i64) -> Result<Value, String> {
    let own = store.new_connection().se()?;
    let _hold = own.source_push_hold().se()?;
    let outcome = || own.source_push_outcome(request).se();
    if let Some(outcome) = outcome()? {
        return Err(format!(
            "the owner landing request {request} ended already ({}): nothing is withdrawn",
            match outcome["reason"].as_str() {
                Some(reason) => format!("refused: {reason}"),
                None => "applied".to_string(),
            }
        ));
    }
    let Some(pending) = pending(&own)?.into_iter().find(|p| p.id == request) else {
        return Err(format!(
            "no owner landing request {request}: nothing is withdrawn"
        ));
    };
    let (_, main) = source_head(&pending.source).map_err(|e| {
        format!(
            "the owner landing request {request}: whether main holds it already cannot be told \
             ({e}); nothing is withdrawn"
        )
    })?;
    if contains(&pending.source, &pending.commit, &main) {
        return Err(format!(
            "the owner landing request {request}: main holds it already: its landing is recorded \
             at the next pass; nothing is withdrawn"
        ));
    }
    record(
        &own,
        &json!({"type": "source.push_refused", "request": request, "reason": WITHDRAWN}),
    )?;
    outcome()?.ok_or_else(|| format!("the withdrawal of request {request} left no record"))
}

pub(super) fn moved_with(
    store: &PostgresStore,
    request: &Request,
    from: &str,
    to: &str,
    extra: &Value,
) -> Result<Outcome, String> {
    let mut move_record = json!({
        "type": "source.moved", "source": request.source, "from": from,
        "to": to, "request": request.id, "by": "human",
    });
    extend_json(&mut move_record, extra);
    let event = record_id(store, &move_record)?;
    for line in crate::drift::main_moved(store, &request.source, (from, to), event, None) {
        println!("integrate: {line}");
    }
    Ok(Outcome::Applied {
        from: from.to_string(),
        to: to.to_string(),
    })
}

fn moved_from(
    source: &str,
    main: &str,
    commit: &str,
    request: i64,
    baselines: &HashSet<&str>,
) -> String {
    let mut only = baselines.iter();
    let (Some(baseline), None) = (only.next(), only.next()) else {
        return main.to_string();
    };
    let parent = |n: u8| {
        git_in(
            source,
            &["rev-parse", "--verify", "--quiet", &format!("{main}^{n}")],
        )
    };
    let ours = if main == commit {
        contains(source, baseline, main)
    } else {
        parent(1).as_deref() == Ok(*baseline)
            && parent(2).as_deref() == Ok(commit)
            && git_in(source, &["log", "-1", "--format=%B", main]).is_ok_and(|msg| {
                msg.lines()
                    .any(|l| l == format!("Spawn-Owner-Request: {request}"))
            })
    };
    if ours {
        (*baseline).to_string()
    } else {
        main.to_string()
    }
}

fn already_landed(
    store: &PostgresStore,
    request: &Request,
    source: &str,
    main: &str,
    commit: &str,
    on_source: &[&Mission],
) -> Result<Outcome, String> {
    let baselines: HashSet<&str> = on_source
        .iter()
        .filter(|m| m.halted.is_none())
        .filter_map(|m| m.baseline.as_deref())
        .filter(|b| *b != main)
        .collect();
    let from = moved_from(source, main, commit, request.id, &baselines);
    let behind: Vec<(i64, &str)> = on_source
        .iter()
        .filter_map(|m| Some((m.id, m.baseline.as_deref()?)))
        .filter(|(_, b)| *b != main)
        .collect();
    match already_on_main(source, main, &from, &behind) {
        AlreadyOnMain::RecoverFrom(baseline) => {
            moved_with(store, request, &baseline, main, &json!({}))
        }
        AlreadyOnMain::NoOp {} => moved_with(store, request, main, main, &json!({})),
        AlreadyOnMain::Behind(reason) => refused_with(store, request, reason, &json!({})),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum AlreadyOnMain {
    RecoverFrom(String),
    NoOp {},
    Behind(String),
}

fn already_on_main(
    source: &str,
    main: &str,
    recovery: &str,
    behind: &[(i64, &str)],
) -> AlreadyOnMain {
    if recovery != main {
        return AlreadyOnMain::RecoverFrom(recovery.to_string());
    }
    if behind.is_empty() {
        return AlreadyOnMain::NoOp {};
    }
    AlreadyOnMain::Behind(behind_reason(source, main, behind))
}

fn behind_reason(source: &str, main: &str, behind: &[(i64, &str)]) -> String {
    let mut by_baseline: BTreeMap<&str, Vec<i64>> = BTreeMap::new();
    for (id, baseline) in behind {
        by_baseline.entry(baseline).or_default().push(*id);
    }
    let (mut waiting, mut moves) = (Vec::new(), Vec::new());
    for (baseline, ids) in &mut by_baseline {
        ids.sort_unstable();
        let names = ids
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let (noun, verb) = if ids.len() == 1 {
            ("mission", "waits")
        } else {
            ("missions", "wait")
        };
        waiting.push(format!("{noun} {names} {verb} at {baseline}"));
        moves.push(format!(
            "`spawn mission moved --source {source} --from {baseline} --to {main}`"
        ));
    }
    let move_word = if moves.len() == 1 {
        "the move main took"
    } else {
        "each move main took"
    };
    format!(
        "main of {source} is {main} already, but {}: record {move_word} with {}",
        waiting.join(" and "),
        moves.join(" and ")
    )
}

pub(super) fn owner_merge(
    source: &str,
    main: &str,
    commit: &str,
    request: i64,
) -> Result<Option<String>, String> {
    let Some(tree) = git_merge_tree(source, main, commit)? else {
        return Ok(None);
    };
    let subject = git_in(source, &["log", "-1", "--format=%s", commit])?;
    let message = owner_message(request, commit, main, &subject);
    commit_landing(source, &[&tree, "-p", main, "-p", commit, "-m", &message]).map(Some)
}

pub(super) fn owner_message(request: i64, commit: &str, main: &str, subject: &str) -> String {
    format!(
        "Owner landing (request {request}): {}\n\n\
         The owner's commit {commit}, landed by `spawn mission push` on main at {main}, which \
         had moved since the commit's base.\n\n\
         Spawn-Owner-Request: {request}\n\
         Spawn-Owner-Commit: {commit}\n",
        cut(subject.trim(), TITLE_CHARS)
    )
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Judged {
    Landed { from: String, to: String },
    Refused(String),
    NoVerdict(String),
    Again(String),
    Ended(String),
}

fn scenarios_in(mirror: &str, commit: &str, scenarios: &Path) -> Option<String> {
    let parts: Vec<String> = scenarios
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    (0..parts.len()).find_map(|from| {
        let inside = parts[from..].join("/");
        let kind = git_in(mirror, &["cat-file", "-t", &format!("{commit}:{inside}")]).ok()?;
        (kind.trim() == "tree").then_some(inside)
    })
}

fn candidate_scenarios(
    mirror: &str,
    candidate: &str,
    inside: &str,
    dir: &Path,
) -> Result<PathBuf, String> {
    let _ = std::fs::remove_dir_all(dir);
    let tree = dir.join("tree");
    std::fs::create_dir_all(&tree).map_err(|e| format!("{}: {e}", tree.display()))?;
    let archive = dir.join("candidate.tar");
    git_in(
        mirror,
        &[
            "archive",
            "--format=tar",
            "-o",
            &archive.to_string_lossy(),
            candidate,
        ],
    )?;
    let untar = std::process::Command::new("tar")
        .args(["-xf"])
        .arg(&archive)
        .args(["-C"])
        .arg(&tree)
        .output()
        .map_err(|e| format!("run tar: {e}"))?;
    let _ = std::fs::remove_file(&archive);
    if !untar.status.success() {
        return Err(format!(
            "tar of the candidate's tree: {}",
            String::from_utf8_lossy(&untar.stderr).trim()
        ));
    }
    let root = std::fs::canonicalize(&tree).map_err(|e| format!("{}: {e}", tree.display()))?;
    let copy = std::fs::canonicalize(tree.join(inside))
        .map_err(|e| format!("{}: {e}", tree.join(inside).display()))?;
    if !copy.starts_with(&root) {
        return Err(format!(
            "{} is outside the candidate's tree",
            copy.display()
        ));
    }
    let protected = copy.join("protected");
    if let Ok(meta) = std::fs::symlink_metadata(&protected)
        && !meta.is_file()
    {
        return Err(format!("{} is not a regular file", protected.display()));
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
        .open(&protected)
        .map_err(|e| format!("empty the copy's protected list: {e}"))?;
    Ok(copy)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Modules {
    Copied,
    Installed,
    Nothing,
    NoVerdict { why: String, log: Option<String> },
}

pub(super) fn controller_modules(
    controller: &Path,
    tree: &Path,
    env: &[(String, String)],
) -> Result<Modules, String> {
    let Ok(source) = std::fs::canonicalize(controller.join("web/node_modules")) else {
        return Ok(Modules::Nothing);
    };
    let web = tree.join("web");
    if std::fs::symlink_metadata(&web).is_err() || !source.is_dir() {
        return Ok(Modules::Nothing);
    }
    if let Some(found) = web_config_refusal(tree) {
        return Ok(Modules::NoVerdict {
            why: format!("{WEB_CONFIG}: {found}"),
            log: None,
        });
    }
    let target = web.join("node_modules");
    if !web.is_dir() || std::fs::symlink_metadata(&target).is_ok() {
        return Ok(Modules::Nothing);
    }
    if let Ok(installed) = std::fs::read(source.join(".pnpm/lock.yaml"))
        && std::fs::read(web.join("pnpm-lock.yaml")).ok().as_deref() != Some(&installed[..])
    {
        return Ok(match install_modules(&web, env) {
            Ok(()) => Modules::Installed,
            Err((why, log)) => {
                let _ = std::fs::remove_dir_all(&target);
                Modules::NoVerdict { why, log }
            }
        });
    }
    let temporary = web.join(".node_modules.copy");
    let _ = std::fs::remove_dir_all(&temporary);
    if let Err(e) = super::copy_tree(&source, &temporary) {
        let _ = std::fs::remove_dir_all(&temporary);
        return Err(format!(
            "copy {} into the candidate's tree failed: {e}",
            source.display()
        ));
    }
    std::fs::rename(&temporary, &target).map_err(|e| {
        let _ = std::fs::remove_dir_all(&temporary);
        format!("{}: {e}", target.display())
    })?;
    Ok(Modules::Copied)
}

fn install_modules(web: &Path, env: &[(String, String)]) -> Result<(), (String, Option<String>)> {
    let mut command = std::process::Command::new("pnpm");
    command
        .args(INSTALL_ARGS)
        .current_dir(web)
        .env_clear()
        .stdin(std::process::Stdio::null())
        .env("LC_ALL", "C");
    for (name, value) in env {
        if name == "PATH" || name == "HOME" {
            command.env(name, value);
        }
    }
    let output = command.output().map_err(|e| {
        (
            format!("{NOT_INSTALLED}: pnpm did not start ({:?})", e.kind()),
            None,
        )
    })?;
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if !output.status.success() {
        if log.contains("ERR_PNPM_NO_OFFLINE") {
            return Err((NOT_IN_STORE.to_string(), Some(log)));
        }
        let code = first_pnpm_code(&log).map_or_else(
            || {
                output
                    .status
                    .code()
                    .map_or_else(|| "killed by a signal".to_string(), |c| format!("exit {c}"))
            },
            str::to_string,
        );
        return Err((
            format!("{NOT_INSTALLED}: pnpm install --frozen-lockfile --offline failed ({code})"),
            Some(log),
        ));
    }
    let installed = std::fs::read(web.join("node_modules/.pnpm/lock.yaml")).ok();
    if installed.is_none() || installed != std::fs::read(web.join("pnpm-lock.yaml")).ok() {
        return Err((
            format!(
                "{NOT_INSTALLED}: the installed set's node_modules/.pnpm/lock.yaml is not its \
                 web/pnpm-lock.yaml"
            ),
            Some(log),
        ));
    }
    Ok(())
}

fn first_pnpm_code(log: &str) -> Option<&str> {
    let rest = &log[log.find("ERR_PNPM_")?..];
    let end = rest
        .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
        .unwrap_or(rest.len());
    Some(&rest[..end])
}

pub(super) fn web_config_refusal(tree: &Path) -> Option<String> {
    type RefusalCheck = (&'static str, fn(&str) -> Option<String>);
    let web = tree.join("web");
    if std::fs::symlink_metadata(&web).is_ok_and(|m| m.file_type().is_symlink()) {
        return Some("web is a symbolic link".to_string());
    }
    let forbidden = [".npmrc", ".pnpmfile.cjs", ".pnpmfile.mjs", "pnpmfile.cjs"];
    for name in forbidden {
        if std::fs::symlink_metadata(web.join(name)).is_ok() {
            return Some(format!("web has {name}"));
        }
    }
    for name in forbidden.into_iter().chain(["pnpm-workspace.yaml"]) {
        if std::fs::symlink_metadata(tree.join(name)).is_ok() {
            return Some(format!("the tree's root has {name}"));
        }
    }
    let checks: [RefusalCheck; 3] = [
        ("pnpm-workspace.yaml", workspace_refusal),
        ("package.json", package_refusal),
        ("pnpm-lock.yaml", lock_refusal),
    ];
    for (name, refusal) in checks {
        let path = web.join(name);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            return Some(format!("web/{name} is not a regular file"));
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Some(format!("web/{name} is not UTF-8 text"));
        };
        if let Some(found) = refusal(&text) {
            return Some(format!("web/{name} {found}"));
        }
    }
    None
}

fn plain(word: &str) -> bool {
    !word.is_empty()
        && word.len() <= 80
        && !word.starts_with(['.', '/'])
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | '/'))
}

pub(super) fn workspace_refusal(text: &str) -> Option<String> {
    let mut seen_key = false;
    for line in text.lines() {
        let body = line.trim_start_matches([' ', '\t']);
        let indent = &line[..line.len() - body.len()];
        if indent.contains('\t') {
            return Some("has a tab indent".to_string());
        }
        if body.is_empty() || body.starts_with('#') {
            continue;
        }
        if !indent.is_empty() {
            if !seen_key {
                return Some("has an indented first setting".to_string());
            }
            continue;
        }
        match body.split_once(':').map(|(k, _)| k) {
            Some(WORKSPACE_KEY) => seen_key = true,
            Some(key) if plain(key) && !key.contains(['@', '/', '.']) => {
                return Some(format!("sets {key}"));
            }
            _ => return Some("has a top-level line that is no plain key".to_string()),
        }
    }
    None
}

pub(super) fn package_refusal(text: &str) -> Option<String> {
    let Ok(Value::Object(package)) = serde_json::from_str::<Value>(text) else {
        return Some("is not a JSON object".to_string());
    };
    for (field, value) in &package {
        if !PACKAGE_FIELDS.contains(&field.as_str()) {
            return Some(if plain(field) {
                format!("has the field {field}")
            } else {
                "has a field outside the reviewed ones".to_string()
            });
        }
        if !DEPENDENCY_FIELDS.contains(&field.as_str()) {
            continue;
        }
        let Some(dependencies) = value.as_object() else {
            return Some(format!("has {field} that is not an object"));
        };
        for (name, spec) in dependencies {
            let ok = spec.as_str().is_some_and(|s| {
                let lower = s.trim_end().to_ascii_lowercase();
                !s.contains([':', '/', '\\'])
                    && !s.trim_start().starts_with('.')
                    && !TARBALLS.iter().any(|t| lower.ends_with(t))
            });
            if !ok {
                return Some(if plain(name) {
                    format!("has a dependency that is not a registry range ({name})")
                } else {
                    "has a dependency that is not a registry range".to_string()
                });
            }
        }
    }
    None
}

pub(super) fn lock_refusal(text: &str) -> Option<String> {
    if text.contains(['\\', '"']) {
        return Some("has a backslash or a double quote".to_string());
    }
    for line in text.lines() {
        let body = line.trim_start();
        if body.is_empty() || body.starts_with('#') {
            continue;
        }
        if let Some(what) = hides_a_key(body) {
            return Some(format!("has {what}"));
        }
        if names_resolution(body) && !integrity_alone(body) {
            return Some("has a resolution that is not an integrity alone".to_string());
        }
        if let Some(found) = scheme_at(body) {
            return Some(found);
        }
    }
    None
}

fn scalar_starts(body: &str) -> Vec<usize> {
    let mut starts = vec![0];
    let bytes = body.as_bytes();
    for at in 0..bytes.len() {
        let next = match bytes[at] {
            b'{' | b'[' => at + 1,
            b':' | b',' | b'-' if matches!(bytes.get(at + 1), Some(b' ' | b'\t')) => {
                if bytes[at] == b'-' && at != 0 {
                    continue;
                }
                at + 2
            }
            _ => continue,
        };
        let mut start = next;
        while matches!(bytes.get(start), Some(b' ' | b'\t')) {
            start += 1;
        }
        if start < bytes.len() {
            starts.push(start);
        }
    }
    starts
}

fn hides_a_key(body: &str) -> Option<&'static str> {
    if body.starts_with('?') {
        return Some("a complex key");
    }
    for start in scalar_starts(body) {
        let rest = &body[start..];
        if rest.starts_with("<<") {
            return Some("a merge key");
        }
        match rest.chars().next() {
            Some('&') => return Some("an anchor"),
            Some('*') => return Some("an alias"),
            Some('!') => return Some("a tag"),
            _ => {}
        }
    }
    None
}

fn names_resolution(body: &str) -> bool {
    let unquoted = body.replace('\'', "");
    scalar_starts(&unquoted).into_iter().any(|s| {
        unquoted[s..]
            .strip_prefix("resolution")
            .is_some_and(|r| r.trim_start().starts_with(':'))
    })
}

fn integrity_alone(body: &str) -> bool {
    body.trim_end()
        .strip_prefix("resolution: {integrity: ")
        .and_then(|r| r.strip_suffix('}'))
        .is_some_and(|h| {
            !h.is_empty()
                && h.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '-'))
        })
}

fn scheme_at(body: &str) -> Option<String> {
    let unquoted = body.replace('\'', "");
    let schemed = |text: &str| {
        let lower = text.to_ascii_lowercase();
        LOCK_SCHEMES.iter().any(|s| lower.starts_with(s))
    };
    let found = scalar_starts(&unquoted)
        .into_iter()
        .any(|s| schemed(&unquoted[s..]))
        || unquoted
            .match_indices('@')
            .any(|(at, _)| schemed(&unquoted[at + 1..]));
    if !found {
        return None;
    }
    let key = unquoted
        .trim_start_matches(['-', ' ', '\t'])
        .split_once(':')
        .map(|(k, _)| k.trim())
        .filter(|k| plain(k) && !k.contains(['@', '/', '.']));
    Some(match key {
        Some(key) => format!("has a value that is not the registry's ({key})"),
        None => "has a value that is not the registry's".to_string(),
    })
}

fn controller_of(gate: &Path, inside: &str) -> PathBuf {
    let mut controller = super::pinned(gate);
    for _ in inside.split('/').filter(|p| !p.is_empty()) {
        controller.pop();
    }
    controller
}

pub(super) type OwnerEnd = Result<Judged, Result<Value, String>>;

pub(super) struct OwnerGate<'a> {
    pub(super) mirror: &'a Path,
    pub(super) main: &'a str,
    pub(super) candidate: &'a str,
    pub(super) scenarios: &'a Path,
    pub(super) own: bool,
    pub(super) gate_env: &'a [(String, String)],
    pub(super) test_database: bool,
    pub(super) required_labels: &'a [String],
}

struct OwnerCandidate<'a> {
    mirror: &'a Path,
    mission: &'a Mission,
    request: &'a Request,
    branch: &'a str,
    main: &'a str,
    candidate: &'a str,
}

impl super::Judge {
    pub(super) fn judge_owner(
        &self,
        store: &PostgresStore,
        mirror: &Path,
        mission: &Mission,
        request: &Request,
        jobs: Option<usize>,
    ) -> Judged {
        let (source, commit) = (request.source.as_str(), request.commit.as_str());
        let mirror_path = mirror.to_string_lossy();
        if let Ok(Some(why)) = ended(store, request.id) {
            return Judged::Ended(why);
        }
        if let Err(error) = sources::refresh(mirror, source) {
            return Judged::NoVerdict(error.into());
        }
        let (branch, main) = match source_head(source) {
            Ok(head) => head,
            Err(error) => return Judged::NoVerdict(error),
        };
        if git_in(&mirror_path, &["rev-parse", "refs/heads/main"])
            .as_deref()
            .map(str::trim)
            != Ok(main.as_str())
        {
            return Judged::Again(format!("main of {source} moved while it was read"));
        }
        let reference = owner_ref(commit);
        if let Err(error) = git_in(
            &mirror_path,
            &[
                "fetch",
                "--quiet",
                "--",
                source,
                &format!("+{reference}:{reference}"),
            ],
        ) {
            return Judged::NoVerdict(format!("fetch {reference} from {source}: {error}"));
        }
        if contains(&mirror_path, commit, &main) {
            return Judged::Again(format!("main ({main}) holds {commit} now"));
        }
        let candidate = if contains(&mirror_path, &main, commit) {
            commit.to_string()
        } else {
            match owner_merge(&mirror_path, &main, commit, request.id) {
                Ok(Some(merge)) => merge,
                Ok(None) => {
                    return refuse_owner(
                        store,
                        request,
                        format!(
                            "the commit {commit} conflicts with main at {main} (by main's merge \
                             rules): merge main into it and push again"
                        ),
                        &json!({"verdict": "conflict"}),
                    );
                }
                Err(error) => return Judged::NoVerdict(error),
            }
        };
        let work = self.root.join("owner-gates").join(request.id.to_string());
        let ctx = OwnerCandidate {
            mirror,
            mission,
            request,
            branch: &branch,
            main: &main,
            candidate: &candidate,
        };
        let judged = self.judge_owner_candidate(store, &ctx, jobs, &work);
        let _ = std::fs::remove_dir_all(&work);
        match judged {
            Ok(verdict) => verdict,
            Err(Ok(extra)) => self.land_owner(store, &ctx, &extra),
            Err(Err(error)) => Judged::NoVerdict(error),
        }
    }

    fn owner_gate_env(&self, scenarios: &Path, jobs: Option<usize>) -> Vec<(String, String)> {
        let mut gate_env = self.judging_env(scenarios, jobs);
        for key in ["SPAWN_GATE_RED_UNSOLVED", "SPAWN_GATE_OWNER_CANDIDATE"] {
            gate_env.retain(|(name, _)| name != key);
            gate_env.push((key.to_string(), "1".to_string()));
        }
        gate_env
    }

    fn judge_owner_candidate(
        &self,
        store: &PostgresStore,
        ctx: &OwnerCandidate<'_>,
        jobs: Option<usize>,
        work: &Path,
    ) -> OwnerEnd {
        let mirror_path = ctx.mirror.to_string_lossy();
        let mission_gate = Path::new(&ctx.mission.gate);
        let inside = scenarios_in(&mirror_path, ctx.candidate, mission_gate);
        let external = inside.is_none()
            && mission_gate.is_dir()
            && scenarios_in(&mirror_path, ctx.main, mission_gate).is_none();
        if inside.is_none() && !external {
            return Ok(refuse_owner(
                store,
                ctx.request,
                format!(
                    "the candidate {} has no scenarios directory where the mission's is ({})",
                    ctx.candidate, ctx.mission.gate
                ),
                &json!({"verdict": "no_scenarios"}),
            ));
        }
        let scenarios = match &inside {
            None => super::pinned(mission_gate),
            Some(inside) => {
                candidate_scenarios(&mirror_path, ctx.candidate, inside, work).map_err(Err)?
            }
        };
        let test_database = super::needs_test_database(&scenarios);
        let gate_env = self.owner_gate_env(&scenarios, jobs);
        let gate = OwnerGate {
            mirror: ctx.mirror,
            main: ctx.main,
            candidate: ctx.candidate,
            scenarios: &scenarios,
            own: inside.is_some(),
            gate_env: &gate_env,
            test_database,
            required_labels: &ctx.mission.node_labels,
        };
        let started = super::now_ms();
        let (judged, judged_here) = match self.owner_on_node(store, ctx.request, &gate) {
            Some(Ok(verdict)) => (Ok(verdict), false),
            Some(Err(why)) => {
                return Ok(Judged::NoVerdict(format!(
                    "{}: {why}",
                    super::remote::REMOTE_REQUIRED
                )));
            }
            None => {
                let controller = inside.as_deref().map_or_else(
                    || scenarios.clone(),
                    |inside| controller_of(mission_gate, inside),
                );
                match self.owner_gate_here(store, ctx.request, &controller, work, &gate) {
                    Ok(judged) => (judged, true),
                    Err(early) => return early,
                }
            }
        };
        let ended = super::now_ms();
        let run = (ctx.mission.id, ended.saturating_sub(started));
        match judged {
            Ok(verdict) if verdict.accepted => Err(Ok(accepted_extra(&verdict, run))),
            Ok(verdict)
                if judged_here
                    && test_database
                    && let Some(fault) =
                        super::host::host_fault(&verdict.reason, &verdict.output, || {
                            self.crash_in(started, ended)
                        }) =>
            {
                Ok(self.no_verdict_kept(
                    store,
                    ctx.request,
                    format!("the gate's rejection was the host's: {fault:?}"),
                    Some(&verdict.output),
                    true,
                ))
            }
            Ok(verdict) => Ok(refuse_owner(
                store,
                ctx.request,
                format!("the owner's gate rejected it: {}", verdict.reason.trim()),
                &json!({"verdict": "rejected", "log": verdict.output, "mission": run.0, "gate_ms": run.1}),
            )),
            Err(failure @ crate::gate::GateFailure::Reaped) => {
                Ok(Judged::NoVerdict(no_verdict(failure)))
            }
            Err(failure) => {
                let (log, again) = (
                    gate_failure_log(&failure).map(str::to_string),
                    repeats(&failure),
                );
                Ok(self.no_verdict_kept(
                    store,
                    ctx.request,
                    no_verdict(failure),
                    log.as_deref(),
                    again,
                ))
            }
        }
    }

    pub(super) fn owner_on_node(
        &self,
        store: &PostgresStore,
        request: &Request,
        gate: &OwnerGate<'_>,
    ) -> Option<Result<crate::gate::Verdict, String>> {
        use super::remote::{PrimaryOutcome, Route};
        let primary = match &self.remote {
            Route::Here => return None,
            Route::Refused(why) => return Some(Err(why.clone())),
            Route::Nodes(primary) => primary,
        };
        if gate.own
            && let Some(controller) = super::inputs::controller_of(gate.scenarios)
            && let Err(error) = name_controller(&controller, gate.candidate)
        {
            return Some(Err(format!(
                "{} cannot name the candidate: {error}",
                controller.join(".controller").display()
            )));
        }
        let whose = format!("owner request {}", request.id);
        let queued = super::remote::PrimaryRequest {
            task: None,
            whose: whose.clone(),
            priority: Some(super::remote::OWNER_PRIORITY),
            prefix: "owner",
            judging_id: super::judging::current_id(),
            repo: gate.mirror,
            base: gate.main,
            candidate: gate.candidate,
            scenarios: gate.scenarios,
            scenario: None,
            gate_env: gate.gate_env,
            test_database: gate.test_database,
            required_labels: gate.required_labels,
            d6_border: None,
        };
        match primary.judge(store, &queued, &self.stop_flag()) {
            PrimaryOutcome::Believed(believed) => {
                let believed = *believed;
                if super::remote::names_no_work_failure(&believed.verdict, gate.test_database) {
                    if !self.remote.judges_here() {
                        return Some(Err(format!(
                            "{}'s rejection names no failure of the work's",
                            believed.job_id
                        )));
                    }
                    println!(
                        "integrate: {whose}: the node's rejection on {} names no failure of the \
                         work's: judged on this host",
                        believed.job_id
                    );
                    return None;
                }
                Some(Ok(believed.verdict))
            }
            PrimaryOutcome::Local { why, .. } => {
                println!("integrate: {whose}: judged on this host (fallback_local): {why}");
                None
            }
            PrimaryOutcome::Refused { why, .. } => Some(Err(why)),
            PrimaryOutcome::Unjudged(unjudged) => Some(Err(unjudged.why)),
            PrimaryOutcome::Stopped => Some(Err(crate::gate::STOPPED.to_string())),
        }
    }

    pub(super) fn owner_gate_here(
        &self,
        store: &PostgresStore,
        request: &Request,
        controller: &Path,
        work: &Path,
        gate: &OwnerGate<'_>,
    ) -> Result<Result<crate::gate::Verdict, crate::gate::GateFailure>, OwnerEnd> {
        use crate::gate::RoomFailure;
        if let Some(refusal) = self.remote.refusal("an owner's landing gate") {
            return Err(Ok(Judged::NoVerdict(no_verdict(refusal))));
        }
        if let Some(judged) = self.give_modules(store, request, controller, &work.join("tree")) {
            return Err(Ok(judged));
        }
        let room = if gate.test_database {
            self.room.clone()
        } else {
            self.room.without_test_database()
        };
        match room.check(&self.gate_env) {
            Ok(_) => {}
            Err(RoomFailure::Short { short, .. }) => {
                return Err(Ok(Judged::NoVerdict(format!(
                    "no room to judge now ({})",
                    short.check()
                ))));
            }
            Err(RoomFailure::Bad(reason)) => return Err(Err(Err(reason))),
        }
        Ok(crate::gate::judge(
            &crate::gate::GateRequest {
                gate: &super::pinned(&self.gate),
                repo: gate.mirror,
                base: gate.main,
                candidate: gate.candidate,
                scenarios: gate.scenarios,
                scenario: None,
            },
            gate.gate_env,
            super::gate_wall_clock(),
            &self.host_load_env,
        )
        .0)
    }

    fn give_modules(
        &self,
        store: &PostgresStore,
        request: &Request,
        controller: &Path,
        tree: &Path,
    ) -> Option<Judged> {
        match controller_modules(controller, tree, &self.gate_env) {
            Ok(Modules::Copied | Modules::Nothing) => None,
            Ok(Modules::Installed) => {
                println!(
                    "integrate: owner request {}: the candidate's web dependencies installed \
                     offline from the host's store",
                    request.id
                );
                None
            }
            Ok(Modules::NoVerdict { why, log }) => {
                println!("integrate: owner request {}: {why}", request.id);
                Some(self.no_verdict_kept(store, request, why, log.as_deref(), true))
            }
            Err(error) => Some(Judged::NoVerdict(error)),
        }
    }

    fn no_verdict_kept(
        &self,
        store: &PostgresStore,
        request: &Request,
        why: String,
        log: Option<&str>,
        repeats: bool,
    ) -> Judged {
        let before = if repeats {
            store
                .source_push_last_no_verdict(request.id)
                .unwrap_or_else(|e| {
                    eprintln!(
                        "integrate: owner request {}: read its last no verdict: {e}",
                        request.id
                    );
                    None
                })
        } else {
            None
        };
        let judging = super::judging::current_id();
        let kept = log.and_then(|log| {
            super::retained::keep(
                &self.root,
                request.id,
                judging.as_deref(),
                log,
                super::retained::KEEP,
            )
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| {
                eprintln!(
                    "integrate: owner request {}: keep its gate's log: {e}",
                    request.id
                );
            })
            .ok()
        });
        let record_val = json!({
            "type": "source.push_no_verdict", "request": request.id, "reason": why, "log": kept,
        });
        if let Err(error) = super::record(store, &record_val) {
            eprintln!(
                "integrate: owner request {}: record its no verdict: {error}",
                request.id
            );
        }
        let stored = spawn_postgres::control_stored_text("source.push_no_verdict", "reason", &why);
        if before.as_deref() == Some(stored.as_str()) {
            return refuse_owner(
                store,
                request,
                format!(
                    "no verdict twice for the same reason ({why}): classify it (candidate \
                     failure, test defect or infrastructure) before requesting again"
                ),
                &json!({"verdict": "no_verdict", "kept_log": kept}),
            );
        }
        Judged::NoVerdict(match kept {
            Some(path) => format!("{why}; the gate's log: {path}"),
            None => why,
        })
    }

    fn land_owner(&self, store: &PostgresStore, ctx: &OwnerCandidate<'_>, extra: &Value) -> Judged {
        let source = ctx.request.source.as_str();
        let mirror_path = ctx.mirror.to_string_lossy();
        let own = match store.new_connection() {
            Ok(own) => own,
            Err(error) => return Judged::NoVerdict(error.to_string()),
        };
        let _hold = match own.source_push_hold() {
            Ok(hold) => hold,
            Err(error) => return Judged::NoVerdict(error.to_string()),
        };
        match ended(&own, ctx.request.id) {
            Ok(None) => {}
            Ok(Some(why)) => return Judged::Ended(why),
            Err(error) => return Judged::NoVerdict(error),
        }
        let graft_pushed = match super::upstream::push_owner_to_graft(
            &mirror_path,
            source,
            ctx.branch,
            ctx.main,
            ctx.candidate,
        ) {
            Ok(pushed) => pushed,
            Err(error) => {
                return Judged::Again(format!("push owner landing to graft for {source}: {error}"));
            }
        };
        let lease = push_lease(&mirror_path, source, ctx.branch, ctx.main, ctx.candidate);
        let moved = lease.is_ok();
        let now = match source_head(source) {
            Ok((_, now)) => now,
            Err(error) => return land_abort(store, ctx, graft_pushed, moved, error, false),
        };
        if now != ctx.candidate {
            return land_abort(
                store,
                ctx,
                graft_pushed,
                moved,
                moved_under_landing(source, &now, lease.err()),
                true,
            );
        }
        if let Err(error) = git_in(
            &mirror_path,
            &["update-ref", "refs/heads/main", ctx.candidate],
        ) {
            return land_abort(
                store,
                ctx,
                graft_pushed,
                true,
                format!("update the mirror's main to {}: {error}", ctx.candidate),
                false,
            );
        }
        if let Err(error) = moved_with(store, ctx.request, ctx.main, ctx.candidate, extra) {
            return land_abort(
                store,
                ctx,
                graft_pushed,
                true,
                format!("record the move: {error}"),
                true,
            );
        }
        if let Ok(mut landed) = self.landed.lock() {
            landed.push(super::warm::Want {
                source: source.to_string(),
                commit: ctx.candidate.to_string(),
                scenarios: PathBuf::from(&ctx.mission.gate),
            });
        }
        Judged::Landed {
            from: ctx.main.to_string(),
            to: ctx.candidate.to_string(),
        }
    }
}

fn accepted_extra(verdict: &crate::gate::Verdict, (mission, gate_ms): (i64, i64)) -> Value {
    let mut extra = json!({"verdict": "accepted", "mission": mission, "gate_ms": gate_ms});
    for (key, vals) in [
        ("validator_defects", &verdict.validator_defects),
        ("quarantined", &verdict.quarantined),
        ("passed", &verdict.passed),
        ("reused", &verdict.reused),
    ] {
        if !vals.is_empty() {
            extra[key] = json!(vals);
        }
    }
    extra
}

fn refuse_owner(store: &PostgresStore, request: &Request, reason: String, extra: &Value) -> Judged {
    match refused_with(store, request, reason.clone(), extra) {
        Ok(_) => Judged::Refused(reason),
        Err(error) => Judged::NoVerdict(format!("record its refusal ({reason}): {error}")),
    }
}

fn moved_under_landing(source: &str, now: &str, lease_err: Option<String>) -> String {
    let lease = lease_err.map_or_else(String::new, |err| format!(": {err}"));
    format!("main of {source} moved to {now} under the owner's landing{lease}")
}

fn land_abort(
    store: &PostgresStore,
    ctx: &OwnerCandidate<'_>,
    graft_pushed: bool,
    local_moved: bool,
    error: String,
    again: bool,
) -> Judged {
    let verdict = |why: String| {
        if again {
            Judged::Again(why)
        } else {
            Judged::NoVerdict(why)
        }
    };
    if !graft_pushed || local_moved {
        return verdict(error);
    }
    match super::upstream::rollback_owner_to_graft(
        ctx.request.source.as_str(),
        ctx.branch,
        ctx.candidate,
        ctx.main,
    ) {
        Ok(true) => verdict(format!(
            "{error} (rolled back the remote Graft branch to {})",
            ctx.main
        )),
        Ok(false) => refuse_owner(
            store,
            ctx.request,
            format!(
                "{error}; the owner landing reached Graft but remote rollback to {} did not run",
                ctx.main
            ),
            &json!({}),
        ),
        Err(rb) => refuse_owner(
            store,
            ctx.request,
            format!(
                "{error}; the owner landing reached Graft at {} and remote rollback to {} failed: {rb}",
                ctx.candidate, ctx.main
            ),
            &json!({}),
        ),
    }
}

pub(super) fn repeats(failure: &crate::gate::GateFailure) -> bool {
    use crate::gate::GateFailure;
    !matches!(
        failure,
        GateFailure::NoRoom { .. }
            | GateFailure::Failed(_)
            | GateFailure::Parameter(_)
            | GateFailure::Reaped
    )
}

fn no_verdict(failure: crate::gate::GateFailure) -> String {
    use crate::gate::GateFailure;
    match failure {
        GateFailure::Aborted { reason, .. } => format!("the owner's gate aborted: {reason}"),
        GateFailure::MainRed { scenario, .. } => format!("main is red on {scenario}"),
        GateFailure::Timeout => "the gate ran past its wall clock".to_string(),
        GateFailure::Reaped => "the integrator that started the gate reaped it".to_string(),
        GateFailure::Failed(error) => format!("the gate could not start: {error}"),
        GateFailure::Parameter(error) => format!("invalid gate parameters: {error}"),
        GateFailure::NoRoom { short, .. } => format!("no room to judge ({})", short.check()),
        GateFailure::HostFault {
            scenario, reason, ..
        } => format!("the host's fault on {scenario}: {reason}"),
        GateFailure::MemoryLimit { scope, .. } => {
            format!("the gate was killed by its memory limit ({scope})")
        }
        GateFailure::CannotJudge { scenario, .. } => format!("the host cannot judge {scenario}"),
        GateFailure::ValidatorDefect { defects, .. } => format!(
            "a validator defect on {} (no verdict: the gate judged it as a task's)",
            defects.join(", ")
        ),
        GateFailure::BaseDisagrees { scenario, .. } => {
            format!("the base disagreed with itself on {scenario}")
        }
    }
}

pub(super) fn judged(
    store: &PostgresStore,
    id: i64,
    said: &str,
    judged: Judged,
    backoff: &Mutex<HashMap<i64, (u32, Instant)>>,
    base: Duration,
) {
    let judged = match judged {
        Judged::NoVerdict(_) | Judged::Again(_) if let Ok(Some(why)) = ended(store, id) => {
            Judged::Ended(why)
        }
        other => other,
    };
    let mut backoff = lock_unpoison(backoff);
    match judged {
        Judged::NoVerdict(why) => {
            let faults = backoff.get(&id).map_or(0, |(f, _)| *f) + 1;
            let wait = super::host_fault_backoff(base, faults);
            backoff.insert(id, (faults, Instant::now() + wait));
            println!(
                "{said}: no verdict ({why}); judged again in {} s",
                wait.as_secs()
            );
        }
        Judged::Again(why) => {
            backoff.remove(&id);
            println!("{said}: judged again: {why}");
        }
        Judged::Refused(reason) => {
            backoff.remove(&id);
            println!("{said}: refused: {reason}");
        }
        Judged::Ended(why) => {
            backoff.remove(&id);
            println!("{said}: its judging is discarded, the request ended: {why}");
        }
        Judged::Landed { from, to } => {
            backoff.remove(&id);
            println!("{said}: accepted, main {from} -> {to}");
        }
    }
}

pub(super) fn name_controller(controller: &Path, commit: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let named = controller.join(".controller");
    match std::fs::remove_file(&named) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&named)?
        .write_all(format!("{commit}\n").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::{AlreadyOnMain, already_on_main, lock_refusal, name_controller, package_refusal};

    const MAIN_PACKAGE: &str = include_str!("../../../../web/package.json");

    const MAIN_LOCK: &str = include_str!("../../../../web/pnpm-lock.yaml");

    /// Unhalted missions at distinct baselines behind main are refused too,
    /// each baseline's move named, in a stable order.
    #[test]
    fn an_already_landed_request_refuses_missions_at_distinct_baselines() {
        let AlreadyOnMain::Behind(reason) =
            already_on_main("/s", "main", "main", &[(9, "b1"), (5, "b0")])
        else {
            panic!("missions behind main are not a no-op");
        };
        assert!(
            reason.contains("mission 5 waits at b0 and mission 9 waits at b1"),
            "{reason}"
        );
        assert!(
            reason.contains("`spawn mission moved --source /s --from b0 --to main`"),
            "{reason}"
        );
        assert!(
            reason.contains("`spawn mission moved --source /s --from b1 --to main`"),
            "{reason}"
        );
        // One baseline's missions are named together, sorted.
        let AlreadyOnMain::Behind(reason) =
            already_on_main("/s", "main", "main", &[(9, "b0"), (5, "b0")])
        else {
            panic!("missions behind main are not a no-op");
        };
        assert!(reason.contains("missions 5, 9 wait at b0"), "{reason}");
    }

    #[test]
    fn a_package_json_holds_plain_fields_alone() {
        assert_eq!(package_refusal(MAIN_PACKAGE), None);
        assert_eq!(
            package_refusal(
                r#"{"name": "w", "private": true, "license": "MIT", "description": "d",
                    "dependencies": {"@hugeicons/react": "^4.4.0", "a": "1.0.0", "b": "latest",
                                     "c": ">=1 <2 || ^3", "d": "*"},
                    "peerDependencies": {"e": "~1.2"}, "optionalDependencies": {}}"#
            ),
            None,
            "registry ranges, dist-tags and scoped names"
        );
        for (text, found) in [
            (r#"{"pnpm": {}}"#, "has the field pnpm"),
            (
                r#"{"packageManager": "pnpm@9"}"#,
                "has the field packageManager",
            ),
            (r#"{"devEngines": {}}"#, "has the field devEngines"),
            (r#"{"engines": {}}"#, "has the field engines"),
            (
                r#"{"dependencies": []}"#,
                "has dependencies that is not an object",
            ),
            (
                r#"{"devDependencies": "x"}"#,
                "has devDependencies that is not an object",
            ),
            ("[]", "is not a JSON object"),
            ("{", "is not a JSON object"),
        ] {
            assert_eq!(package_refusal(text).as_deref(), Some(found), "{text}");
        }
        for spec in [
            "\"file:/home/u/.config\"",
            "\"link:../x\"",
            "\"github:o/r\"",
            "\"npm:react@19\"",
            "\"workspace:*\"",
            "\"portal:../p\"",
            "\"git+https://h/r.git\"",
            "\"https://h/x.tgz\"",
            "\"o/r\"",
            "\"../x\"",
            "\".\"",
            "\"~/x\"",
            "\"x.tgz\"",
            "1",
            "null",
        ] {
            let text = format!(r#"{{"dependencies": {{"x": {spec}}}}}"#);
            assert_eq!(
                package_refusal(&text).as_deref(),
                Some("has a dependency that is not a registry range (x)"),
                "{text}"
            );
        }
    }

    #[test]
    fn a_lockfile_resolves_from_the_registry_alone() {
        assert_eq!(lock_refusal(MAIN_LOCK), None);
        let good = "lockfileVersion: '9.0'\n\nsettings:\n  autoInstallPeers: true\n  \
                    excludeLinksFromLockfile: false\n\nimporters:\n\n  .:\n    dependencies:\n      \
                    get-caller-file:\n        specifier: '*'\n        version: 2.0.5\n\n\
                    packages:\n\n  get-caller-file@2.0.5:\n    resolution: {integrity: \
                    sha512-abc/+=}\n    engines: {node: 6.* || 8.* || >= 10.*}\n\n  \
                    terminal-link@2.1.1:\n    resolution: {integrity: sha512-xyz}\n\n  \
                    '@types/react@19.0.0':\n    resolution: {integrity: sha512-q}\n\n\
                    snapshots:\n\n  get-caller-file@2.0.5: {}\n";
        assert_eq!(lock_refusal(good), None, "file- and link-named packages");
        for (text, found) in [
            (
                "      made-up-b:\n        version: link:/home/u/.config\n",
                "has a value that is not the registry's (version)",
            ),
            (
                "        version: file:../x\n",
                "has a value that is not the registry's (version)",
            ),
            (
                "        specifier: 'npm:react@19'\n",
                "has a value that is not the registry's (specifier)",
            ),
            (
                "        version: github:o/r\n",
                "has a value that is not the registry's (version)",
            ),
            (
                "  secretpkg@file:../x:\n",
                "has a value that is not the registry's",
            ),
            (
                "  'x@link:/etc': {}\n",
                "has a value that is not the registry's",
            ),
            (
                "    resolution: {tarball: http://h/x.tgz}\n",
                "has a resolution that is not an integrity alone",
            ),
            (
                "    resolution: {directory: ../x, type: directory}\n",
                "has a resolution that is not an integrity alone",
            ),
            (
                "    resolution: {integrity: sha512-a, tarball: file:x}\n",
                "has a resolution that is not an integrity alone",
            ),
            (
                "    resolution:\n      directory: ../x\n",
                "has a resolution that is not an integrity alone",
            ),
            (
                "    'resolution': {directory: ../x}\n",
                "has a resolution that is not an integrity alone",
            ),
            (
                "    {resolution: {directory: ../x}}\n",
                "has a resolution that is not an integrity alone",
            ),
            ("    ? version\n    : link:/x\n", "has a complex key"),
            ("    <<: *base\n", "has a merge key"),
            ("    base: &base {}\n", "has an anchor"),
            ("    version: *v\n", "has an alias"),
            ("    version: !!str x\n", "has a tag"),
            (
                "        version: \"\\x6cink:/x\"\n",
                "has a backslash or a double quote",
            ),
            (
                "  \"made-up-b@\\x6cink:/x\": {}\n",
                "has a backslash or a double quote",
            ),
            (
                "    \"r\\x65solution\": {directory: ../x}\n",
                "has a backslash or a double quote",
            ),
            (
                "        version: \"1.0.0\"\n",
                "has a backslash or a double quote",
            ),
            (
                "        version: 1.0.0\\\n",
                "has a backslash or a double quote",
            ),
        ] {
            assert_eq!(lock_refusal(text).as_deref(), Some(found), "{text}");
        }
    }

    /// A staged candidate's `.controller` names the candidate whatever its
    /// tree brought: a forged commit is replaced, and a symbolic link is
    /// unlinked, never written through; a directory of that name fails.
    #[test]
    fn the_controller_names_the_candidate_never_what_its_tree_brought() {
        let dir = std::env::temp_dir().join(format!("owner-controller-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let candidate = "c".repeat(40);
        let named = dir.join(".controller");
        let read = || std::fs::read_to_string(&named).unwrap();

        std::fs::write(&named, format!("{}\n", "f".repeat(40))).unwrap();
        name_controller(&dir, &candidate).expect("named");
        assert_eq!(read(), format!("{candidate}\n"));

        let outside = dir.join("outside");
        std::fs::write(&outside, "kept\n").unwrap();
        std::fs::remove_file(&named).unwrap();
        std::os::unix::fs::symlink(&outside, &named).unwrap();
        name_controller(&dir, &candidate).expect("named");
        assert!(!std::fs::symlink_metadata(&named).unwrap().is_symlink());
        assert_eq!(read(), format!("{candidate}\n"));
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "kept\n");

        std::fs::remove_file(&named).unwrap();
        name_controller(&dir, &candidate).expect("named");
        assert_eq!(read(), format!("{candidate}\n"));

        std::fs::remove_file(&named).unwrap();
        std::fs::create_dir(&named).unwrap();
        assert!(name_controller(&dir, &candidate).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
#[path = "owner_tests.rs"]
mod owner_tests;
