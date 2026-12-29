//! Native `spawn ops controller`: immutable read-only controller tree manager.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

use crate::config;

use super::upgrade_state::{
    FileLock, atomic_symlink, chmod, default_rsi_dir, dir_entries, err, exists, is_dir, is_exec,
    is_hex40, is_reg, is_sym, lstat, mkdir, next_val, redact_line, remove_tree, sha256_bytes,
    sha256_file, tmp_id,
};

const SLOTS: [(&str, &str, &str); 3] = [
    ("legacy", "bin/spawn-gate", "gate-sha256"),
    (
        "x86_64",
        "bin/spawn-gate-linux-x86_64",
        "gate-linux-x86_64-sha256",
    ),
    (
        "aarch64",
        "bin/spawn-gate-linux-aarch64",
        "gate-linux-aarch64-sha256",
    ),
];
const USAGE: &str = "usage: spawn ops controller [--live-dir <dir>] update|verify|gc|list|path ...";

fn valid_name(name: &str) -> Result<(), String> {
    let mut cs = name.chars();
    let ok = cs.next().is_some_and(|x| x.is_ascii_lowercase())
        && cs.all(|x| x.is_ascii_lowercase() || x.is_ascii_digit() || x == '-');
    ensure!(ok, "invalid controller name '{name}'");
    Ok(())
}

fn rlink(path: &Path) -> Option<String> {
    fs::read_link(path)
        .ok()
        .map(|t| t.to_string_lossy().into_owned())
}

fn git_commit(gd: &Path, rev: &str) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.arg(format!("--git-dir={}", gd.display()));
    let spec = format!("{rev}^{{commit}}");
    let out = cmd
        .args(["rev-parse", "--verify", "--quiet", &spec])
        .output()
        .map_err(err("git"))?;
    ensure!(out.status.success(), "no commit {rev}");
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    ensure!(is_hex40(&sha), "bad commit '{sha}'");
    Ok(sha)
}

fn lock_ro(root: &Path, cur: &Path) -> Result<(), String> {
    let meta = lstat(cur)?;
    if meta.file_type().is_symlink() || cur == root.join("web/node_modules") {
        return Ok(());
    }
    if meta.is_dir() {
        for (_, child) in dir_entries(cur)? {
            lock_ro(root, &child)?;
        }
    }
    if meta.is_dir() || meta.is_file() {
        chmod(cur, meta.permissions().mode() & !0o222)?;
    }
    Ok(())
}

fn git_show_optional(gd: &Path, commit: &str, rel: &str) -> Result<Option<Vec<u8>>, String> {
    let spec = format!("{commit}:{rel}");
    let present = Command::new("git")
        .arg(format!("--git-dir={}", gd.display()))
        .args(["cat-file", "-e", &spec])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !present {
        return Ok(None);
    }
    let out = Command::new("git")
        .arg(format!("--git-dir={}", gd.display()))
        .args(["show", &spec])
        .output()
        .map_err(err("git"))?;
    ensure!(out.status.success(), "git show {spec} failed");
    Ok(Some(out.stdout))
}

fn modules_lock_matches(nm: &Path, expected_lock: &[u8]) -> bool {
    if is_sym(nm) || !is_dir(nm) {
        return false;
    }
    let pnpm_dir = nm.join(".pnpm");
    if is_sym(&pnpm_dir) || !is_dir(&pnpm_dir) {
        return false;
    }
    let lock_path = pnpm_dir.join("lock.yaml");
    !is_sym(&lock_path) && fs::read(&lock_path).ok().as_deref() == Some(expected_lock)
}

fn format_install_detail(stdout: &[u8], stderr: &[u8]) -> String {
    const MAX_CHARS: usize = 300;
    let primary = if stderr.iter().any(|b| !b.is_ascii_whitespace()) {
        stderr
    } else {
        stdout
    };
    let text = String::from_utf8_lossy(primary);
    let mut lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() > 1
        && lines
            .last()
            .is_some_and(|l| l.starts_with("web-install: pnpm install failed in "))
    {
        lines.pop();
    }
    let joined = redact_line(&lines.join(" | "));
    let count = joined.chars().count();
    if count <= MAX_CHARS {
        joined
    } else {
        joined.chars().skip(count - MAX_CHARS).collect()
    }
}

fn install_web_deps(
    stage: &Path,
    installer_roots: &[&Path],
    name: &str,
    commit: &str,
    expected_lock: &[u8],
) -> Result<(), String> {
    let web_dir = stage.join("web");
    if is_sym(&web_dir) || !is_dir(&web_dir) {
        return Err(format!(
            "refusing to publish controller {name}-{commit} without web/node_modules: \
             stage web/ directory is missing or a symlink"
        ));
    }
    let nm = web_dir.join("node_modules");
    if exists(&nm) {
        ensure!(
            modules_lock_matches(&nm, expected_lock),
            "refusing to publish controller {name}-{commit} without matching web/node_modules: \
             archive supplies web/node_modules that does not match web/pnpm-lock.yaml"
        );
        return Ok(());
    }
    let Some(installer) = installer_roots.iter().find_map(|root| {
        let scripts = root.join("scripts");
        let cand = scripts.join("web-install.sh");
        (!is_sym(&scripts) && is_reg(&cand)).then_some(cand)
    }) else {
        return Err(format!(
            "refusing to publish controller {name}-{commit} without web/node_modules: \
             scripts/web-install.sh not found to install web deps offline"
        ));
    };
    let out = Command::new("sh")
        .arg(&installer)
        .arg(&web_dir)
        .args(["--offline", "--strict=web"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| {
            format!(
                "refusing to publish controller {name}-{commit} without web/node_modules: \
                 failed to run {}: {e}",
                installer.display()
            )
        })?;
    if !out.status.success() {
        let detail = format_install_detail(&out.stdout, &out.stderr);
        let tail = if detail.is_empty() {
            String::new()
        } else {
            format!(": {detail}")
        };
        return Err(format!(
            "refusing to publish controller {name}-{commit} without web/node_modules: \
             scripts/web-install.sh --offline --strict=web failed ({}){tail}",
            out.status
        ));
    }
    ensure!(
        modules_lock_matches(&nm, expected_lock),
        "refusing to publish controller {name}-{commit} without matching web/node_modules: \
         installed web/node_modules/.pnpm/lock.yaml does not match web/pnpm-lock.yaml"
    );
    Ok(())
}

struct StageCtx<'a> {
    gd: &'a Path,
    name: &'a str,
    commit: &'a str,
    stage: &'a Path,
    nm: Option<&'a Path>,
    web_lock: Option<&'a [u8]>,
    installer_roots: &'a [&'a Path],
    slots: &'a BTreeMap<&'static str, PathBuf>,
}

fn stage_gen(ctx: &StageCtx<'_>) -> Result<(), String> {
    let StageCtx {
        gd,
        name,
        commit,
        stage,
        nm,
        web_lock,
        installer_roots,
        slots,
    } = ctx;
    let mut gcmd = Command::new("git");
    gcmd.arg(format!("--git-dir={}", gd.display()))
        .args(["archive", commit]);
    gcmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut ch = gcmd.spawn().map_err(err("git"))?;
    let g_out = ch.stdout.take().ok_or("git stdout")?;
    let mut tcmd = Command::new("tar");
    tcmd.args(["-x", "-C"]).arg(stage).stdin(Stdio::from(g_out));
    let t_ok = tcmd.status().map_err(err("tar"))?.success();
    let g_ok = ch.wait_with_output().map_err(err("git"))?.status.success();
    ensure!(g_ok && t_ok, "git archive | tar failed for {commit}");
    let bad_bin = lstat(&stage.join("bin")).is_ok_and(|m| !m.is_dir());
    ensure!(!bad_bin, "archive has non-dir bin");
    for rel in [".controller", ".deps", SLOTS[0].1, SLOTS[1].1, SLOTS[2].1] {
        ensure!(!exists(&stage.join(rel)), "commit already supplies {rel}");
    }
    if let Some(nm) = nm {
        if is_dir(&stage.join("web")) && !exists(&stage.join("web/node_modules")) {
            let mut cp = Command::new("cp");
            let ok = cp
                .arg("-a")
                .arg(nm)
                .arg(stage.join("web/node_modules"))
                .status()
                .map_err(err("cp"))?;
            ensure!(ok.success(), "web/node_modules copy failed");
        }
    } else if let Some(want) = web_lock {
        install_web_deps(stage, installer_roots, name, commit, want)?;
    }
    if !slots.is_empty() {
        mkdir(&stage.join("bin"))?;
    }
    for &(lb, rel, _) in &SLOTS {
        if let Some(src) = slots.get(lb) {
            ensure!(is_exec(src), "gate slot {lb} not regular exec");
            let dst = stage.join(rel);
            fs::copy(src, &dst).map_err(err("copy slot"))?;
            chmod(&dst, 0o555)?;
            let same = sha256_file(src)? == sha256_file(&dst)?;
            ensure!(same, "slot {rel} SHA-256 mismatch");
        }
    }
    fs::write(stage.join(".controller"), format!("{commit}\n")).map_err(err(".controller"))?;
    lock_ro(stage, stage)
}

fn target_reusable(
    target: &Path,
    slots: &BTreeMap<&'static str, PathBuf>,
    web_lock: Option<&[u8]>,
) -> bool {
    let ro = lstat(target).is_ok_and(|m| m.is_dir() && (m.permissions().mode() & 0o222) == 0);
    let same_slots = SLOTS.iter().all(|&(lb, rel, _)| {
        let p = target.join(rel);
        slots.get(lb).map_or_else(
            || !exists(&p),
            |s| is_exec(&p) && sha256_file(&p).ok() == sha256_file(s).ok(),
        )
    });
    let valid_web =
        web_lock.is_none_or(|want| modules_lock_matches(&target.join("web/node_modules"), want));
    ro && same_slots && valid_web
}

fn choose_target(
    dir: &Path,
    name: &str,
    commit: &str,
    slots: &BTreeMap<&'static str, PathBuf>,
    web_lock: Option<&[u8]>,
) -> PathBuf {
    let primary = dir.join(format!("{name}-{commit}"));
    if !exists(&primary) || target_reusable(&primary, slots, web_lock) {
        return primary;
    }
    let keys: Vec<_> = slots.keys().collect();
    let web_tag = web_lock.map_or_else(|| "none".to_string(), |b| sha256_bytes(b)[..8].to_string());
    let fp = sha256_bytes(format!("{commit}:{keys:?}:web={web_tag}").as_bytes());
    let base_name = format!("{name}-{commit}-{}", &fp[..8]);
    let base = dir.join(&base_name);
    if !exists(&base) || target_reusable(&base, slots, web_lock) {
        return base;
    }
    let mut n = 2u64;
    loop {
        let cand = dir.join(format!("{base_name}.g{n}"));
        if !exists(&cand) || target_reusable(&cand, slots, web_lock) {
            return cand;
        }
        n += 1;
    }
}

pub(super) fn update_with(
    live: &Path,
    name: &str,
    gd: &Path,
    cref: &str,
    mut nm: Option<PathBuf>,
    mut slots: BTreeMap<&'static str, PathBuf>,
) -> Result<PathBuf, String> {
    valid_name(name)?;
    let commit = git_commit(gd, cref)?;
    let web_lock = git_show_optional(gd, &commit, "web/pnpm-lock.yaml")?;
    if let Some(ref provided) = nm {
        ensure!(
            !is_sym(provided) && is_dir(provided),
            "refusing to publish controller {name}-{commit}: web/node_modules at {} is not a real directory",
            provided.display()
        );
        if let Some(want) = web_lock.as_deref() {
            ensure!(
                modules_lock_matches(provided, want),
                "refusing to publish controller {name}-{commit}: web/node_modules at {} does not match web/pnpm-lock.yaml",
                provided.display()
            );
        }
    }
    let dir = live.join("controllers");
    let _lock = FileLock::acquire(&dir.join(format!(".{name}.lock")), true)?;
    let cur_d = dir.join(name);
    let prev_d = dir.join(format!("{name}.prev"));
    for cand in [&cur_d, &prev_d] {
        if !cand.is_dir() {
            continue;
        }
        let cand_nm = cand.join("web/node_modules");
        if nm.is_none()
            && !is_sym(&cand_nm)
            && is_dir(&cand_nm)
            && web_lock
                .as_deref()
                .is_none_or(|want| modules_lock_matches(&cand_nm, want))
        {
            nm = Some(cand_nm);
        }
        for &(lb, rel, _) in &SLOTS {
            if !slots.contains_key(lb) && is_exec(&cand.join(rel)) {
                slots.insert(lb, cand.join(rel));
            }
        }
    }
    let needs_gate = Command::new("git")
        .arg(format!("--git-dir={}", gd.display()))
        .args([
            "cat-file",
            "-e",
            &format!("{commit}:deploy/gate/pin-manifest.json"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if needs_gate && slots.is_empty() {
        return Err(format!(
            "refusing to publish controller {name}-{commit} without an executable bin/spawn-gate*"
        ));
    }
    let target = choose_target(&dir, name, &commit, &slots, web_lock.as_deref());
    if !exists(&target) {
        let stage = dir.join(format!(".{name}-{commit}.tmp.{}", tmp_id()));
        let _ = remove_tree(&stage);
        mkdir(&stage)?;
        let installer_roots = [cur_d.as_path(), prev_d.as_path(), stage.as_path()];
        let ctx = StageCtx {
            gd,
            name,
            commit: &commit,
            stage: &stage,
            nm: nm.as_deref(),
            web_lock: web_lock.as_deref(),
            installer_roots: &installer_roots,
            slots: &slots,
        };
        let res =
            stage_gen(&ctx).and_then(|()| fs::rename(&stage, &target).map_err(err("publish")));
        if let Err(e) = res {
            let _ = remove_tree(&stage);
            return Err(e);
        }
    }
    let tbase = target
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("bad target")?;
    let link = dir.join(name);
    ensure!(
        !exists(&link) || is_sym(&link),
        "not symlink: {}",
        link.display()
    );
    let cur = rlink(&link);
    if cur.as_deref() != Some(tbase) {
        if let Some(old) = cur {
            atomic_symlink(&old, &dir.join(format!("{name}.prev")))?;
        }
        atomic_symlink(tbase, &link)?;
    }
    let _ = gc_unlocked(&dir, name);
    Ok(target)
}

pub(crate) fn update_controller(
    live: &Path,
    name: &str,
    gd: &Path,
    commit: &str,
) -> Result<PathBuf, String> {
    update_with(live, name, gd, commit, None, BTreeMap::new())
}

pub(crate) fn sync_spawn(live: &Path) -> Result<(), String> {
    let ctrl = live.join("controllers/spawn");
    let mis = live.join("missions/spawn.git");
    if !ctrl.is_dir() || !mis.is_dir() {
        return Ok(());
    }
    let Ok(raw) = fs::read_to_string(ctrl.join(".controller")) else {
        return Ok(());
    };
    let cur = raw.trim();
    let Ok(main) = git_commit(&mis, "main") else {
        return Ok(());
    };
    let cur_web_ok = git_show_optional(&mis, &main, "web/pnpm-lock.yaml")
        .ok()
        .flatten()
        .is_none_or(|want| modules_lock_matches(&ctrl.join("web/node_modules"), &want));
    if is_hex40(cur)
        && ((cur != main && git_commit(&mis, cur).is_ok()) || (cur == main && !cur_web_ok))
    {
        update_controller(live, "spawn", &mis, &main)?;
    }
    Ok(())
}

fn gen_busy(dir: &Path, path: &Path, base: &str) -> bool {
    let pfx = format!("{base}.");
    for (name, _) in dir_entries(&dir.join(".pins")).unwrap_or_default() {
        if let Some(pid) = name.strip_prefix(&pfx).and_then(|s| s.parse::<u32>().ok())
            && Path::new(&format!("/proc/{pid}")).exists()
        {
            return true;
        }
    }
    let Ok(phys) = fs::canonicalize(path) else {
        return true;
    };
    let inside = |t: &Path| t == phys || t.starts_with(&phys) || t == path || t.starts_with(path);
    let Some(jd) = config::workspace_root_dir()
        .map(|w| w.join("judgings"))
        .filter(|d| d.is_dir())
    else {
        return false;
    };
    for (_, ep) in dir_entries(&jd).unwrap_or_default() {
        let jf = ep.join("judging.json");
        if !exists(&jf) {
            continue;
        }
        let val = fs::read_to_string(&jf)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok());
        let Some(val) = val else {
            return true;
        };
        let hit = |k: &str| {
            val[k]
                .as_str()
                .is_some_and(|x| !x.is_empty() && inside(Path::new(x)))
        };
        if hit("gate") || hit("scenarios") {
            return true;
        }
    }
    false
}

pub(super) fn is_gen(name: &str, base: &str) -> bool {
    let Some(rest) = base.strip_prefix(&format!("{name}-")) else {
        return false;
    };
    if rest.len() == 40 {
        return is_hex40(rest);
    }
    rest.len() >= 49
        && rest.get(..40).is_some_and(is_hex40)
        && rest.as_bytes().get(40) == Some(&b'-')
}

fn gc_unlocked(dir: &Path, name: &str) -> Result<Vec<String>, String> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let cur = rlink(&dir.join(name));
    let prev = rlink(&dir.join(format!("{name}.prev")));
    let tmp = format!(".{name}-");
    let mut out = Vec::new();
    for (base, path) in dir_entries(dir)? {
        let cand = (base.starts_with(&tmp) && base.contains(".tmp.")) || is_gen(name, &base);
        if !cand || cur.as_deref() == Some(&base) || prev.as_deref() == Some(&base) {
            continue;
        }
        if !gen_busy(dir, &path, &base) {
            remove_tree(&path)?;
            out.push(base);
        }
    }
    out.sort();
    Ok(out)
}

pub(crate) fn verify_controller(live: &Path, name: &str) -> Result<String, String> {
    valid_name(name)?;
    let dir = live.join("controllers");
    let link = dir.join(name);
    ensure!(is_sym(&link), "no active controller symlink");
    let target = rlink(&link).ok_or("readlink failed")?;
    let gdir = dir.join(&target);
    let raw = fs::read_to_string(gdir.join(".controller"))
        .map_err(|_| format!("{target}: no .controller"))?;
    let commit = raw.trim();
    ensure!(is_hex40(commit), "{target}: bad .controller");
    let mut sum = format!("verify {name} -> {target} commit={commit}");
    let mut found_slots = 0usize;
    for &(_, rel, key) in &SLOTS {
        let path = gdir.join(rel);
        if exists(&path) {
            ensure!(is_exec(&path), "{target}: {rel} not regular exec");
            found_slots += 1;
            let _ = write!(&mut sum, " {key}={}", sha256_file(&path)?);
        }
    }
    if gdir.join("deploy/gate/pin-manifest.json").is_file() {
        ensure!(
            found_slots > 0,
            "{target}: carries no executable bin/spawn-gate* slot"
        );
    }
    let lock_path = gdir.join("web/pnpm-lock.yaml");
    if !is_sym(&lock_path) && is_reg(&lock_path) {
        let want = fs::read(&lock_path).map_err(err("read web/pnpm-lock.yaml"))?;
        ensure!(
            modules_lock_matches(&gdir.join("web/node_modules"), &want),
            "{target}: web/node_modules is missing or does not match web/pnpm-lock.yaml"
        );
    }
    Ok(sum)
}

pub(crate) fn list_controllers(live: &Path, name: &str) -> Result<Vec<String>, String> {
    valid_name(name)?;
    let dir = live.join("controllers");
    let cur = rlink(&dir.join(name));
    let prev = rlink(&dir.join(format!("{name}.prev")));
    let mut bases: Vec<String> = dir_entries(&dir)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(b, _)| is_gen(name, &b).then_some(b))
        .collect();
    bases.sort();
    let mut rows = Vec::with_capacity(bases.len());
    for base in bases {
        let path = dir.join(&base);
        let raw = fs::read_to_string(path.join(".controller")).ok();
        let commit = raw
            .as_deref()
            .map_or(&base[name.len() + 1..name.len() + 41], str::trim);
        let role = if cur.as_deref() == Some(&base) {
            "current"
        } else {
            "generation"
        };
        let pv = if prev.as_deref() == Some(&base) {
            ",prev"
        } else {
            ""
        };
        let slot = |rel: &str| -> String {
            let sp = path.join(rel);
            if !exists(&sp) {
                "-".into()
            } else if !is_exec(&sp) {
                "symlink".into()
            } else {
                sha256_file(&sp).map_or_else(|_| "unreadable".into(), |h| h[..16].into())
            }
        };
        let (s0, s1, s2) = (slot(SLOTS[0].1), slot(SLOTS[1].1), slot(SLOTS[2].1));
        rows.push(format!(
            "{role}{pv}\t{base}\tcommit={commit}\tgate={s0};x86_64={s1};aarch64={s2}"
        ));
    }
    Ok(rows)
}

pub(crate) fn gc_controller(live: &Path, name: &str) -> Result<Vec<String>, String> {
    valid_name(name)?;
    let dir = live.join("controllers");
    let _lock = FileLock::acquire(&dir.join(format!(".{name}.lock")), true)?;
    gc_unlocked(&dir, name)
}

pub(crate) fn run(args: &[String]) -> Result<i32, String> {
    let (mut live, mut rest) = (default_rsi_dir(), args);
    if rest.len() >= 2 && rest[0] == "--live-dir" {
        live = PathBuf::from(&rest[1]);
        rest = &rest[2..];
    }
    let Some((cmd, tail)) = rest.split_first() else {
        return Err(USAGE.into());
    };
    match cmd.as_str() {
        "update" => run_update_cli(&live, tail),
        "verify" | "gc" | "list" | "path" => {
            let [name] = tail else {
                return Err(format!("usage: spawn ops controller {cmd} <name>"));
            };
            match cmd.as_str() {
                "verify" => println!("{}", verify_controller(&live, name)?),
                "gc" => gc_controller(&live, name)?
                    .iter()
                    .for_each(|r| eprintln!("controller: removed {r}")),
                "list" => list_controllers(&live, name)?
                    .iter()
                    .for_each(|r| println!("{r}")),
                _ => {
                    valid_name(name)?;
                    println!("{}", live.join("controllers").join(name).display());
                }
            }
            Ok(0)
        }
        "-h" | "--help" => {
            println!("{USAGE}");
            Ok(0)
        }
        _ => Err(USAGE.into()),
    }
}

fn run_update_cli(live: &Path, args: &[String]) -> Result<i32, String> {
    let (mut pos, mut slots, mut idx) = (Vec::new(), BTreeMap::new(), 0);
    while idx < args.len() {
        match args[idx].as_str() {
            "--gate-linux-x86_64" => {
                slots.insert(
                    "x86_64",
                    next_val(args, &mut idx, "--gate-linux-x86_64")?.into(),
                );
            }
            "--gate-linux-aarch64" => {
                slots.insert(
                    "aarch64",
                    next_val(args, &mut idx, "--gate-linux-aarch64")?.into(),
                );
            }
            other if other.starts_with('-') => return Err(format!("unknown option: {other}")),
            other => pos.push(other),
        }
        idx += 1;
    }
    let ok = (3..=5).contains(&pos.len());
    ensure!(
        ok,
        "usage: spawn ops controller update <name> <git> <commit> [<nm>] [<gate>]"
    );
    let nm = pos.get(3).filter(|s| !s.is_empty()).map(PathBuf::from);
    if let Some(gate) = pos.get(4).filter(|s| !s.is_empty()) {
        slots.insert("legacy", PathBuf::from(gate));
    }
    let out = update_with(live, pos[0], Path::new(pos[1]), pos[2], nm, slots)?;
    println!("{}", out.display());
    Ok(0)
}
