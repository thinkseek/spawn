//! Provenance planning commands (`revert --plan`, `split --plan --paths`, `compose --plan`).

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use super::index::{self, RawDiff};

pub(crate) const THROUGH_THE_GATE: &str = "Run the commands in a task's workspace and report \
     the task: the candidate is judged and landed by the gate like any other work. Nothing was \
     written: no ref, no object.";

const PLAN_IDENTITY: (&str, &str) = ("spawn-prov-plan", "plan@localhost");
static VIEWS: AtomicU64 = AtomicU64::new(0);

/// Throwaway bare git view reading objects via `objects/info/alternates`; deleted on drop.
pub(crate) struct View {
    dir: PathBuf,
}

impl View {
    pub(crate) fn of(git_dir: &str) -> Result<Self, String> {
        let objects = output_of(
            crate::sources::controller_git().args([
                "--git-dir",
                git_dir,
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "objects",
            ]),
            None,
            "rev-parse",
        )?;
        let objects = String::from_utf8_lossy(&objects).trim().to_string();
        if objects.is_empty() {
            return Err(format!("{git_dir} names no objects directory"));
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let view = Self {
            dir: std::env::temp_dir().join(format!(
                "spawn-prov-view-{}-{nanos:x}-{}",
                std::process::id(),
                VIEWS.fetch_add(1, Ordering::Relaxed)
            )),
        };
        output_of(
            crate::sources::controller_git()
                .args(["init", "--quiet", "--bare", "--template="])
                .arg(&view.dir),
            None,
            "init",
        )?;
        let info = view.dir.join("objects").join("info");
        std::fs::create_dir_all(&info).map_err(|e| format!("create {}: {e}", info.display()))?;
        std::fs::write(info.join("alternates"), format!("{objects}\n"))
            .map_err(|e| format!("write the view's alternates: {e}"))?;
        Ok(view)
    }

    pub(crate) fn path(&self) -> String {
        self.dir.to_string_lossy().to_string()
    }

    fn run(&self, args: &[&str], indexed: bool, input: Option<&[u8]>) -> Result<Output, String> {
        let mut cmd = crate::sources::controller_git();
        cmd.arg("--git-dir").arg(&self.dir).args(args);
        if indexed {
            cmd.env("GIT_INDEX_FILE", self.dir.join("plan-index"));
        }
        let (name, email) = PLAN_IDENTITY;
        cmd.env("GIT_AUTHOR_NAME", name)
            .env("GIT_AUTHOR_EMAIL", email)
            .env("GIT_COMMITTER_NAME", name)
            .env("GIT_COMMITTER_EMAIL", email);
        run_with_input(&mut cmd, input)
    }

    pub(crate) fn git(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        checked(
            self.run(args, false, None)?,
            args.first().copied().unwrap_or_default(),
        )
    }

    fn git_indexed(&self, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, String> {
        checked(
            self.run(args, true, input)?,
            args.first().copied().unwrap_or_default(),
        )
    }

    fn line(&self, args: &[&str]) -> Result<String, String> {
        Ok(String::from_utf8_lossy(&self.git(args)?).trim().to_string())
    }
}

impl Drop for View {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn run_with_input(cmd: &mut Command, input: Option<&[u8]>) -> Result<Output, String> {
    use std::io::Write as _;
    let Some(input) = input else {
        return cmd.output().map_err(|e| format!("run git: {e}"));
    };
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("run git: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("git has no stdin")?;
    let bytes = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&bytes));
    let output = child
        .wait_with_output()
        .map_err(|e| format!("run git: {e}"))?;
    let _ = writer.join();
    Ok(output)
}

fn output_of(cmd: &mut Command, input: Option<&[u8]>, name: &str) -> Result<Vec<u8>, String> {
    checked(run_with_input(cmd, input)?, name)
}

fn checked(output: Output, name: &str) -> Result<Vec<u8>, String> {
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!(
            "git {name}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pick {
    pub(crate) label: String,
    pub(crate) base: String,
    pub(crate) result: String,
    pub(crate) merge: bool,
}

impl Pick {
    fn mainline(&self) -> &'static str {
        if self.merge { "-m 1 " } else { "" }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Merged {
    Clean(String),
    Conflict(Vec<String>),
}

fn merge(
    view: &View,
    attributes: &str,
    base: &str,
    ours: &str,
    theirs: &str,
) -> Result<Merged, String> {
    let output = view.run(
        &[
            &format!("--attr-source={attributes}"),
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            &format!("--merge-base={base}"),
            ours,
            theirs,
        ],
        false,
        None,
    )?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines();
    let tree = lines.next().unwrap_or_default().trim().to_string();
    match output.status.code() {
        Some(0) => Ok(Merged::Clean(tree)),
        Some(1) => Ok(Merged::Conflict(
            lines
                .take_while(|l| !l.is_empty())
                .map(str::to_string)
                .collect(),
        )),
        _ => Err(format!(
            "git merge-tree: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

fn diffs(view: &View, from: &str, to: &str) -> Result<Vec<RawDiff>, String> {
    index::parse_raw(&view.git(&["diff-tree", "-r", "-z", "--no-renames", from, to])?)
}

fn changed(view: &View, from: &str, to: &str) -> Result<Vec<Value>, String> {
    Ok(diffs(view, from, to)?
        .iter()
        .map(|d| {
            json!({
                "path": index::stored_path(&d.path),
                "before": d.old.as_deref().map(index::git1),
                "after": d.new.as_deref().map(index::git1),
            })
        })
        .collect())
}

pub(crate) fn shell_quoted(text: &str) -> String {
    if !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:=@%+,".contains(&b))
    {
        return text.to_string();
    }
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn check_tree(tree: &str) -> String {
    format!("test \"$(git write-tree)\" = {tree}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Wanted {
    Whole(String),
    Part { path: String, lines: String },
}

pub(crate) fn wanted_paths(text: &str) -> Vec<Wanted> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let is_lines = |part: &str| {
        let mut b = part.splitn(2, '-');
        b.next().is_some_and(digits) && b.next().is_none_or(digits)
    };
    text.split(',')
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .map(|w| match w.rsplit_once(':') {
            Some((path, part)) if !path.is_empty() && is_lines(part) => Wanted::Part {
                path: path.to_string(),
                lines: part.to_string(),
            },
            _ => Wanted::Whole(w.trim_end_matches('/').to_string()),
        })
        .collect()
}

fn binary(view: &View, base: &str, result: &str, path: &str) -> bool {
    let spec = format!(":(literal){path}");
    for (a, b) in [
        (base, result),
        (index::EMPTY_TREE, result),
        (index::EMPTY_TREE, base),
    ] {
        let out = view
            .git(&["diff", "--numstat", "--no-renames", a, b, "--", &spec])
            .unwrap_or_default();
        if let Some(line) = String::from_utf8_lossy(&out).lines().next() {
            return line.starts_with("-\t-\t");
        }
    }
    false
}

pub(crate) fn refusal(view: &View, plan: &str, pick: &Pick, path: &str, lines: &str) -> Value {
    let is_bin = binary(view, &pick.base, &pick.result, path);
    eprintln!(
        "prov: refused a partial-file {plan} of {path}:{lines} in {} (granularity: file{})",
        pick.label,
        if is_bin { ", binary" } else { "" }
    );
    json!({
        "plan": plan, "refused": true, "granularity": "file",
        "change": pick.label, "path": path, "lines": lines, "binary": is_bin,
        "reason": if is_bin {
            "a binary file is split and composed by whole file only"
        } else {
            "a split or compose inside one text file is not built in this version (decisions B4, B7): name whole files"
        },
    })
}

pub(crate) fn revert(view: &View, onto: &str, pick: &Pick) -> Result<Value, String> {
    let mut commands = vec![
        format!("git switch --detach {onto}"),
        format!("git revert --no-commit {}{}", pick.mainline(), pick.result),
    ];
    Ok(match merge(view, onto, &pick.result, onto, &pick.base)? {
        Merged::Clean(tree) => {
            commands.push(check_tree(&tree));
            commands.push(format!(
                "git commit -m {}",
                shell_quoted(&format!("Revert {}", pick.label))
            ));
            json!({
                "plan": "revert", "change": pick.label, "onto": onto,
                "base": pick.base, "result": pick.result, "tree": tree,
                "conflicts": [], "paths": changed(view, onto, &tree)?,
                "commands": commands, "note": THROUGH_THE_GATE,
            })
        }
        Merged::Conflict(paths) => json!({
            "plan": "revert", "change": pick.label, "onto": onto,
            "base": pick.base, "result": pick.result, "tree": null,
            "conflicts": paths, "commands": commands,
            "note": "The revert conflicts on these paths: resolve them in the task's workspace before reporting it.",
        }),
    })
}

pub(crate) fn split(view: &View, pick: &Pick, wanted: &[String]) -> Result<Value, String> {
    let all = diffs(view, &pick.base, &pick.result)?;
    let mut chosen: Vec<&RawDiff> = Vec::new();
    for path in wanted {
        let under = format!("{path}/");
        let mut found = false;
        for diff in &all {
            let name = diff.path.as_slice();
            if name == path.as_bytes() || name.starts_with(under.as_bytes()) {
                found = true;
                if !chosen.iter().any(|s| s.path == diff.path) {
                    chosen.push(diff);
                }
            }
        }
        if !found {
            return Err(format!("{} does not touch {path}", pick.label));
        }
    }
    if chosen.len() == all.len() {
        return Err(format!(
            "--paths names every path {} touched: there is nothing to split",
            pick.label
        ));
    }
    let zero = "0".repeat(
        all.iter()
            .find_map(|d| d.old.as_ref().or(d.new.as_ref()))
            .map_or(40, String::len),
    );
    let mut input = Vec::new();
    for d in &chosen {
        let head = d.new.as_ref().map_or_else(
            || format!("0 {zero}\t"),
            |oid| format!("{} {oid}\t", d.new_mode),
        );
        input.extend_from_slice(head.as_bytes());
        input.extend_from_slice(&d.path);
        input.push(0);
    }
    view.git_indexed(&["read-tree", &pick.base], None)?;
    view.git_indexed(&["update-index", "-z", "--index-info"], Some(&input))?;
    let first = String::from_utf8_lossy(&view.git_indexed(&["write-tree"], None)?)
        .trim()
        .to_string();
    let result_tree = view.line(&["rev-parse", &format!("{}^{{tree}}", pick.result)])?;
    let first_paths: Vec<String> = chosen.iter().map(|d| index::stored_path(&d.path)).collect();
    let rest: Vec<String> = all
        .iter()
        .filter(|d| !chosen.iter().any(|s| s.path == d.path))
        .map(|d| index::stored_path(&d.path))
        .collect();
    let specs: Vec<String> = wanted
        .iter()
        .map(|p| shell_quoted(&format!(":(literal){p}")))
        .collect();
    Ok(json!({
        "plan": "split", "change": pick.label, "granularity": "file",
        "base": pick.base, "result": pick.result,
        "parts": [
            {
                "paths": first_paths, "tree": first,
                "commands": [
                    format!("git switch --detach {}", pick.base),
                    format!("git checkout --no-overlay {} -- {}", pick.result, specs.join(" ")),
                    check_tree(&first),
                    format!("git commit -m {}", shell_quoted(&format!("Split 1/2 of {}", pick.label))),
                ],
            },
            {
                "paths": rest, "tree": result_tree,
                "commands": [
                    format!("git checkout --no-overlay {} -- :/", pick.result),
                    check_tree(&result_tree),
                    format!("git commit -m {}", shell_quoted(&format!("Split 2/2 of {}", pick.label))),
                ],
            },
        ],
        "note": THROUGH_THE_GATE,
    }))
}

pub(crate) fn compose(view: &View, onto: &str, picks: &[Pick]) -> Result<Value, String> {
    let mut commands = vec![format!("git switch --detach {onto}")];
    let mut current = onto.to_string();
    let mut steps = Vec::new();
    let labels: Vec<&str> = picks.iter().map(|p| p.label.as_str()).collect();
    for (step, pick) in picks.iter().enumerate() {
        commands.push(format!(
            "git cherry-pick --no-commit {}{}",
            pick.mainline(),
            pick.result
        ));
        match merge(view, onto, &pick.base, &current, &pick.result)? {
            Merged::Clean(tree) => {
                steps.push(json!({"change": pick.label, "tree": tree}));
                if step + 1 == picks.len() {
                    commands.push(check_tree(&tree));
                    commands.push(format!(
                        "git commit -m {}",
                        shell_quoted(&format!("Compose {}", labels.join(", ")))
                    ));
                    return Ok(json!({
                        "plan": "compose", "onto": onto, "changes": labels, "steps": steps,
                        "tree": tree, "conflicts": [], "paths": changed(view, onto, &tree)?,
                        "commands": commands, "note": THROUGH_THE_GATE,
                    }));
                }
                current = view.line(&[
                    "commit-tree",
                    "--no-gpg-sign",
                    &tree,
                    "-p",
                    &current,
                    "-m",
                    "plan step",
                ])?;
            }
            Merged::Conflict(paths) => {
                return Ok(json!({
                    "plan": "compose", "onto": onto, "changes": labels, "steps": steps,
                    "tree": null, "conflicted_at": pick.label, "conflicts": paths,
                    "commands": commands,
                    "note": "The compose conflicts at this Change on these paths: resolve them in the task's workspace before reporting it.",
                }));
            }
        }
    }
    Err("compose names no Change".to_string())
}

#[cfg(test)]
pub(crate) fn exists(view: &View) -> bool {
    view.dir.exists()
}
