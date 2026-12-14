//! Internal, source-agnostic repository & workload store (`spawn source`):
//! manages `<root>/<name>.git`, `<root>/<name>.meta.json`, and
//! `<root>/<name>.scenarios/` under `SPAWN_SOURCES_ROOT`.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Flags;
use crate::sources::{MissionSource, controller_git};

pub(crate) const USAGE: &str = "usage: spawn source init <name> [--kind git|task|dataset|scratch] [--from <dir|url>] [--branch <branch>] [--verify <cmd>] [--description <text>] [--sources-root <dir>]\n       \
                                spawn source list [--json] [--sources-root <dir>]\n       \
                                spawn source show <name> [--json] [--sources-root <dir>]\n       \
                                spawn source sync <name> [--from <dir|url>] [--branch <branch>] [--sources-root <dir>]\n       \
                                spawn source export <name> --to <dir|url> [--branch <branch>] [--sources-root <dir>]";

const VALID_KINDS: [&str; 4] = ["git", "task", "dataset", "scratch"];

const DEFAULT_VERIFY_SCRIPT: &str = r#"#!/usr/bin/env bash
set -euo pipefail
if [ -n "${SPAWN_GATE_BASE:-}" ] && [ -n "${SPAWN_GATE_CANDIDATE:-}" ] && [ "${SPAWN_GATE_BASE}" = "${SPAWN_GATE_CANDIDATE}" ]; then
    echo "candidate commit equals base commit" >&2
    exit 1
fi
if [ -f "Cargo.toml" ]; then
    cargo test --offline || cargo test
elif [ -f "package.json" ]; then
    npm test
elif ls test_*.py *_test.py >/dev/null 2>&1 || [ -d "tests" ]; then
    python3 -m unittest discover -s . -v
else
    # Generic internal task/dataset/scratch verification: require non-empty diff.
    git --git-dir="${SPAWN_GATE_REPO:?}" diff --quiet "${SPAWN_GATE_BASE:?}" "${SPAWN_GATE_CANDIDATE:?}" && exit 1 || true
fi
"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SourceMeta {
    pub(crate) v: u32,
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) description: String,
    pub(crate) created_at_ms: u64,
    pub(crate) updated_at_ms: u64,
    pub(crate) upstream: Option<String>,
    pub(crate) upstream_branch: Option<String>,
    pub(crate) repo_path: String,
    pub(crate) scenarios_path: String,
    pub(crate) verify_command: Option<String>,
}

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    fn s<'a>(v: &'a Value, k: &str, def: &'a str) -> &'a str {
        v[k].as_str().unwrap_or(def)
    }
    let Some((verb, tail)) = rest.split_first() else {
        return Err(USAGE.to_string());
    };
    match verb.as_str() {
        "list" => {
            let flags = Flags::parse_with_switches(tail, &["json"])?;
            let rows = list(&resolve_sources_root(&flags)?)?;
            if flags.switch("json") {
                print_json(&json!(rows));
            } else {
                for r in &rows {
                    println!(
                        "{}\t{}\t{}\t{}",
                        s(r, "name", ""),
                        s(r, "kind", ""),
                        s(r, "head", "-"),
                        s(r, "repo_path", "")
                    );
                }
            }
        }
        "show" => {
            let (name, flags) = parse_named_flags(tail)?;
            let out = show(&resolve_sources_root(&flags)?, &name)?;
            if flags.switch("json") {
                print_json(&out);
            } else {
                println!(
                    "{}\t{}\t{}\t{}\t{}",
                    s(&out, "name", ""),
                    s(&out, "kind", ""),
                    s(&out, "head", "-"),
                    s(&out, "repo_path", ""),
                    s(&out, "scenarios_path", "")
                );
            }
        }
        "init" | "sync" | "export" => {
            let (name, flags) = parse_named_flags(tail)?;
            let out = match verb.as_str() {
                "init" => init(&name, &flags)?,
                "sync" => sync(&name, &flags)?,
                _ => export(&name, &flags)?,
            };
            print_json(&out);
        }
        other => return Err(format!("unknown `spawn source` verb `{other}`\n{USAGE}")),
    }
    Ok(0)
}

fn parse_named_flags(tail: &[String]) -> Result<(String, Flags), String> {
    let (positional, flag_args) = match tail.first() {
        Some(first) if !first.starts_with("--") => (Some(first.clone()), &tail[1..]),
        _ => (None, tail),
    };
    let flags = Flags::parse_with_switches(flag_args, &["json"])?;
    let name = match (positional, flags.get("name")) {
        (Some(pos), Some(flag)) if pos != flag => {
            return Err(format!(
                "conflicting source names `{pos}` and `--name {flag}`"
            ));
        }
        (Some(pos), _) => pos,
        (None, Some(flag)) => flag,
        (None, None) => return Err(format!("source <name> is required\n{USAGE}")),
    };
    validate_slug(&name)?;
    Ok((name, flags))
}

pub(crate) fn validate_slug(name: &str) -> Result<(), String> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with(['.', '-'])
        && !name.contains("..")
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        });
    if !valid {
        return Err(format!(
            "source name {name:?} must match [a-z0-9][a-z0-9._-]{{0,63}} without `..`"
        ));
    }
    Ok(())
}

pub(crate) fn resolve_sources_root(flags: &Flags) -> Result<PathBuf, String> {
    if let Some(raw) = flags
        .get("sources-root")
        .or_else(|| crate::env_value("SPAWN_SOURCES_ROOT"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return std::path::absolute(raw).map_err(|e| format!("--sources-root: {e}"));
    }
    let home = crate::env_value("HOME").unwrap_or_else(|| "/root".into());
    Ok(PathBuf::from(home).join(".local/share/spawn-sources"))
}

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

fn print_json(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".into())
    );
}

fn meta_path(root: &Path, name: &str) -> PathBuf {
    root.join(format!("{name}.meta.json"))
}

fn is_remote_origin(text: &str) -> bool {
    text.contains("://")
        || (!text.starts_with('/')
            && !text.starts_with("./")
            && !text.starts_with("../")
            && text.contains('@')
            && text.contains(':'))
}

fn ingest_origin(
    bare: &Path,
    origin_raw: &str,
    branch: Option<&str>,
    name: &str,
) -> Result<String, String> {
    let trimmed = origin_raw.trim();
    if trimmed.is_empty() {
        return Err("source origin cannot be blank".into());
    }
    if is_remote_origin(trimmed) {
        let url = MissionSource::parse(trimmed)?.as_str().to_string();
        fetch_remote_into_main(bare, &url, branch)?;
        return Ok(url);
    }
    let abs = std::path::absolute(trimmed).map_err(|e| format!("resolve path {trimmed:?}: {e}"))?;
    if !abs.exists() {
        return Err(format!(
            "local source path {} does not exist",
            abs.display()
        ));
    }
    if abs.join(".git").exists()
        || git_at("--git-dir", &abs, &["rev-parse", "--is-bare-repository"])
            .is_ok_and(|o| o.trim() == "true")
    {
        fetch_remote_into_main(bare, &abs.display().to_string(), branch)?;
    } else {
        let tmp = TempWorkDir::new(&format!("spawn-source-ingest-{name}"))?;
        copy_dir_excluding_git(&abs, &tmp.0)?;
        commit_dir_to_bare(&tmp.0, bare, &format!("Initialize internal source {name}"))?;
    }
    Ok(abs.display().to_string())
}

pub(crate) fn init(name: &str, flags: &Flags) -> Result<Value, String> {
    validate_slug(name)?;
    let root = resolve_sources_root(flags)?;
    fs::create_dir_all(&root)
        .map_err(|e| format!("create sources root {}: {e}", root.display()))?;
    let (bare, meta_file, scenarios) = (
        root.join(format!("{name}.git")),
        meta_path(&root, name),
        root.join(format!("{name}.scenarios")),
    );
    if bare.exists() || meta_file.exists() {
        return Err(format!(
            "source {name:?} already exists under {}",
            root.display()
        ));
    }
    let kind = flags.get("kind").unwrap_or_else(|| "git".into());
    if !VALID_KINDS.contains(&kind.as_str()) {
        return Err(format!(
            "--kind must be one of {}, not {kind:?}",
            VALID_KINDS.join(", ")
        ));
    }
    let description = flags
        .get("description")
        .unwrap_or_else(|| format!("Internal Spawn {kind} source `{name}`"));
    let (verify_cmd, branch, from) = (flags.get("verify"), flags.get("branch"), flags.get("from"));
    let mut upstream_recorded = None;
    let init_result = (|| -> Result<String, String> {
        run_git(&["init", "--bare", &bare.display().to_string()])?;
        git_at(
            "--git-dir",
            &bare,
            &["symbolic-ref", "HEAD", "refs/heads/main"],
        )?;
        if let Some(origin_raw) = from.as_deref() {
            upstream_recorded = Some(ingest_origin(&bare, origin_raw, branch.as_deref(), name)?);
        } else {
            seed_internal_repo(&bare, name, &kind, &description)?;
        }
        write_scenarios(&scenarios, verify_cmd.as_deref())?;
        let head = read_main_head(&bare)?;
        let ts = now_ms();
        write_meta(
            &meta_file,
            &SourceMeta {
                v: 1,
                name: name.to_string(),
                kind: kind.clone(),
                description: description.clone(),
                created_at_ms: ts,
                updated_at_ms: ts,
                upstream: upstream_recorded.clone(),
                upstream_branch: branch.clone(),
                repo_path: bare.display().to_string(),
                scenarios_path: scenarios.display().to_string(),
                verify_command: verify_cmd.clone(),
            },
        )?;
        Ok(head)
    })();
    let head = match init_result {
        Ok(head) => head,
        Err(error) => {
            let _ = fs::remove_dir_all(&bare);
            let _ = fs::remove_dir_all(&scenarios);
            let _ = fs::remove_file(&meta_file);
            return Err(error);
        }
    };
    Ok(json!({
        "name": name, "kind": kind, "repo": bare.display().to_string(),
        "scenarios": scenarios.display().to_string(), "head": head, "upstream": upstream_recorded,
    }))
}

pub(crate) fn list(root: &Path) -> Result<Vec<Value>, String> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut names: Vec<String> = fs::read_dir(root)
        .map_err(|e| format!("read {}: {e}", root.display()))?
        .filter_map(Result::ok)
        .filter_map(|e| {
            e.file_name()
                .to_str()
                .and_then(|f| f.strip_suffix(".meta.json"))
                .map(str::to_string)
        })
        .collect();
    names.sort();
    names.into_iter().map(|name| show(root, &name)).collect()
}

pub(crate) fn show(root: &Path, name: &str) -> Result<Value, String> {
    validate_slug(name)?;
    let meta = read_meta(&meta_path(root, name))?;
    let head = read_main_head(Path::new(&meta.repo_path)).ok();
    let mut scenario_files: Vec<String> = fs::read_dir(&meta.scenarios_path)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .collect();
    scenario_files.sort();
    Ok(json!({
        "v": meta.v, "name": meta.name, "kind": meta.kind, "description": meta.description,
        "repo_path": meta.repo_path, "scenarios_path": meta.scenarios_path,
        "scenario_files": scenario_files, "head": head, "upstream": meta.upstream,
        "upstream_branch": meta.upstream_branch, "verify_command": meta.verify_command,
        "created_at_ms": meta.created_at_ms, "updated_at_ms": meta.updated_at_ms,
    }))
}

pub(crate) fn sync(name: &str, flags: &Flags) -> Result<Value, String> {
    validate_slug(name)?;
    let root = resolve_sources_root(flags)?;
    let meta_file = meta_path(&root, name);
    let mut meta = read_meta(&meta_file)?;
    let bare = PathBuf::from(&meta.repo_path);
    let origin_raw = flags
        .get("from")
        .or_else(|| meta.upstream.clone())
        .ok_or_else(|| format!("source {name:?} has no upstream and --from was not given"))?;
    let branch = flags.get("branch").or_else(|| meta.upstream_branch.clone());
    ingest_origin(&bare, &origin_raw, branch.as_deref(), name)?;
    meta.updated_at_ms = now_ms();
    write_meta(&meta_file, &meta)?;
    Ok(json!({ "name": name, "head": read_main_head(&bare)?, "synced_from": origin_raw }))
}

pub(crate) fn export(name: &str, flags: &Flags) -> Result<Value, String> {
    validate_slug(name)?;
    let root = resolve_sources_root(flags)?;
    let meta = read_meta(&meta_path(&root, name))?;
    let bare = PathBuf::from(&meta.repo_path);
    let head = read_main_head(&bare)?;
    let to_raw = flags.required("to")?;
    let target_branch = flags.get("branch").unwrap_or_else(|| "main".into());
    let refspec = format!("refs/heads/main:refs/heads/{target_branch}");
    let exported_to = if is_remote_origin(&to_raw) {
        let validated = MissionSource::parse(&to_raw)?;
        git_at("--git-dir", &bare, &["push", validated.as_str(), &refspec])?;
        validated.as_str().to_string()
    } else {
        let dest = std::path::absolute(&to_raw).map_err(|e| format!("--to: {e}"))?;
        let dest_str = dest.display().to_string();
        if dest.join("objects").is_dir() && dest.join("HEAD").is_file() {
            git_at("--git-dir", &bare, &["push", &dest_str, &refspec])?;
        } else {
            fs::create_dir_all(&dest).map_err(|e| format!("create export dir {dest_str}: {e}"))?;
            export_archive_to_dir(&bare, &head, &dest)?;
        }
        dest_str
    };
    Ok(json!({ "name": name, "exported_to": exported_to, "branch": target_branch, "head": head }))
}

fn export_archive_to_dir(bare: &Path, commit: &str, dest: &Path) -> Result<(), String> {
    let tar_bytes = controller_git()
        .args([
            "--git-dir",
            &bare.display().to_string(),
            "archive",
            "--format=tar",
            commit,
        ])
        .output()
        .map_err(|e| format!("git archive: {e}"))?;
    if !tar_bytes.status.success() {
        return Err(format!(
            "git archive failed: {}",
            String::from_utf8_lossy(&tar_bytes.stderr).trim()
        ));
    }
    let mut child = std::process::Command::new("tar")
        .args(["-x", "-C", &dest.display().to_string()])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn tar: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&tar_bytes.stdout)
            .map_err(|e| format!("write tar archive: {e}"))?;
    }
    let status = child.wait().map_err(|e| format!("wait tar: {e}"))?;
    if !status.success() {
        return Err(format!("tar extract failed with {status}"));
    }
    Ok(())
}

fn run_git(args: &[&str]) -> Result<String, String> {
    let out = controller_git()
        .args(args)
        .output()
        .map_err(|e| format!("run git {}: {e}", args.first().copied().unwrap_or("")))?;
    if !out.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn git_at(flag: &str, dir: &Path, args: &[&str]) -> Result<String, String> {
    let d = dir.display().to_string();
    let mut full = Vec::with_capacity(args.len() + 2);
    full.extend([flag, d.as_str()]);
    full.extend_from_slice(args);
    run_git(&full)
}

fn read_main_head(bare: &Path) -> Result<String, String> {
    git_at("--git-dir", bare, &["rev-parse", "refs/heads/main"])
}

fn fetch_remote_into_main(bare: &Path, url: &str, branch: Option<&str>) -> Result<(), String> {
    let refspec = branch.map_or_else(
        || "+HEAD:refs/heads/main".into(),
        |b| format!("+refs/heads/{b}:refs/heads/main"),
    );
    git_at("--git-dir", bare, &["fetch", "--depth=1", url, &refspec])
        .or_else(|_| git_at("--git-dir", bare, &["fetch", url, &refspec]))?;
    git_at(
        "--git-dir",
        bare,
        &["symbolic-ref", "HEAD", "refs/heads/main"],
    )?;
    Ok(())
}

fn seed_internal_repo(
    bare: &Path,
    name: &str,
    kind: &str,
    description: &str,
) -> Result<(), String> {
    let tmp = TempWorkDir::new(&format!("spawn-source-seed-{name}"))?;
    fs::write(
        tmp.0.join("README.md"),
        format!("# {name}\n\nKind: {kind}\n\n{description}\n"),
    )
    .map_err(|e| format!("write README.md: {e}"))?;
    let manifest = json!({ "v": 1, "name": name, "kind": kind, "description": description });
    fs::write(
        tmp.0.join("SOURCE.json"),
        serde_json::to_string_pretty(&manifest).unwrap_or_default() + "\n",
    )
    .map_err(|e| format!("write SOURCE.json: {e}"))?;
    commit_dir_to_bare(&tmp.0, bare, &format!("Initialize internal source {name}"))
}

fn commit_dir_to_bare(work: &Path, bare: &Path, message: &str) -> Result<(), String> {
    git_at("-C", work, &["init"])?;
    git_at("-C", work, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
    git_at("-C", work, &["add", "-A"])?;
    if git_at("-C", work, &["status", "--porcelain"])?.is_empty() {
        fs::write(work.join(".gitkeep"), "").map_err(|e| format!("write .gitkeep: {e}"))?;
        git_at("-C", work, &["add", ".gitkeep"])?;
    }
    git_at(
        "-C",
        work,
        &[
            "-c",
            "user.name=Spawn Internal Store",
            "-c",
            "user.email=spawn@local",
            "commit",
            "-m",
            message,
        ],
    )?;
    git_at(
        "-C",
        work,
        &[
            "push",
            "-f",
            &bare.display().to_string(),
            "HEAD:refs/heads/main",
        ],
    )?;
    Ok(())
}

fn copy_dir_excluding_git(src: &Path, dst: &Path) -> Result<(), String> {
    for entry in fs::read_dir(src)
        .map_err(|e| format!("read {}: {e}", src.display()))?
        .filter_map(Result::ok)
    {
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let (from, to) = (entry.path(), dst.join(&name));
        let meta = entry
            .metadata()
            .map_err(|e| format!("stat {}: {e}", from.display()))?;
        if meta.is_dir() {
            fs::create_dir_all(&to).map_err(|e| format!("mkdir {}: {e}", to.display()))?;
            copy_dir_excluding_git(&from, &to)?;
        } else if meta.is_file() {
            fs::copy(&from, &to)
                .map_err(|e| format!("copy {} to {}: {e}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

fn write_scenarios(scenarios: &Path, verify_cmd: Option<&str>) -> Result<(), String> {
    fs::create_dir_all(scenarios)
        .map_err(|e| format!("create scenarios {}: {e}", scenarios.display()))?;
    fs::write(scenarios.join("no-test-database"), "")
        .map_err(|e| format!("write no-test-database: {e}"))?;
    let script = verify_cmd.map_or_else(
        || DEFAULT_VERIFY_SCRIPT.to_string(),
        |cmd| format!("#!/usr/bin/env bash\nset -euo pipefail\n{cmd}\n"),
    );
    let verify_path = scenarios.join("verify.sh");
    fs::write(&verify_path, script).map_err(|e| format!("write {}: {e}", verify_path.display()))?;
    let mut perms = fs::metadata(&verify_path)
        .map_err(|e| format!("stat {}: {e}", verify_path.display()))?
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&verify_path, perms)
        .map_err(|e| format!("chmod {}: {e}", verify_path.display()))
}

fn write_meta(path: &Path, meta: &SourceMeta) -> Result<(), String> {
    let body = serde_json::to_string_pretty(meta).map_err(|e| format!("encode metadata: {e}"))?;
    fs::write(path, format!("{body}\n")).map_err(|e| format!("write {}: {e}", path.display()))
}

fn read_meta(path: &Path) -> Result<SourceMeta, String> {
    let raw = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("parse {}: {e}", path.display()))
}

struct TempWorkDir(PathBuf);
impl TempWorkDir {
    fn new(prefix: &str) -> Result<Self, String> {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| format!("create temp dir {}: {e}", dir.display()))?;
        Ok(Self(dir))
    }
}
impl Drop for TempWorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::{export, init, list, show, sync, validate_slug};
    use crate::Flags;
    use serde_json::json;

    fn flags(args: &[&str]) -> Flags {
        Flags::parse(&args.iter().map(|s| (*s).to_string()).collect::<Vec<_>>()).expect("flags")
    }

    #[test]
    fn validates_slug_names() {
        for good in ["a", "flake-doctor", "internal.audit_01"] {
            assert!(validate_slug(good).is_ok(), "{good}");
        }
        for bad in ["", "../etc", ".hidden", "-bad", "HasUpper", "a/b", "a..b"] {
            assert!(validate_slug(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn internal_non_git_task_and_local_dir_lifecycle_works_without_github() {
        let scratch = spawn_host::Scratch::new("spawn-managed-sources");
        let root = scratch.join("sources");
        let root_arg = root.display().to_string();

        let created = init(
            "internal-ledger",
            &flags(&[
                "--kind",
                "task",
                "--description",
                "Internal benchmark ledger",
                "--sources-root",
                &root_arg,
            ]),
        )
        .expect("init task");
        assert_eq!(
            (&created["name"], &created["kind"], &created["upstream"]),
            (&json!("internal-ledger"), &json!("task"), &json!(null))
        );
        for rel in [
            "internal-ledger.git/HEAD",
            "internal-ledger.scenarios/verify.sh",
            "internal-ledger.scenarios/no-test-database",
        ] {
            assert!(root.join(rel).is_file(), "{rel}");
        }

        let local = scratch.join("local-proj");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join("hello.txt"), "v1\n").unwrap();
        let local_s = local.display().to_string();
        let ingested = init(
            "local-proj",
            &flags(&[
                "--kind",
                "git",
                "--from",
                &local_s,
                "--verify",
                "grep -q v2 hello.txt || grep -q v1 hello.txt",
                "--sources-root",
                &root_arg,
            ]),
        )
        .expect("init local dir");
        assert_eq!(ingested["kind"], json!("git"));
        assert_eq!(list(&root).unwrap().len(), 2);
        assert_eq!(
            show(&root, "local-proj").unwrap()["upstream"],
            json!(local_s)
        );

        std::fs::write(local.join("hello.txt"), "v2\n").unwrap();
        let synced = sync("local-proj", &flags(&["--sources-root", &root_arg])).unwrap();
        assert_ne!(synced["head"], ingested["head"]);

        let export_dir = scratch.join("exported");
        let exp_s = export_dir.display().to_string();
        export(
            "local-proj",
            &flags(&["--to", &exp_s, "--sources-root", &root_arg]),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(export_dir.join("hello.txt")).unwrap(),
            "v2\n"
        );
    }
}
