//! Scratch folder ownership and lease CLI (`spawn scratch claim|renew|release`).

use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{FlockOperation, Mode, OFlags};
use serde_json::{Value, json};

pub(crate) const OWNER_FILE: &str = ".spawn-owner";
const LOCK_FILE: &str = ".spawn-owner.lock";
const HOUR_MS: i64 = 3_600_000;
const LEASE_HOURS: i64 = 24;
const MOST_HOURS: i64 = 168;

pub(crate) const USAGE: &str = "usage: spawn scratch claim <dir> --agent <name> --objective <mission>/<objective> \
                     [--build <path>]... [--lease-hours <h>]\n       \
                     spawn scratch renew <dir> [--lease-hours <h>]\n       \
                     spawn scratch release <dir>\n       \
                     spawn scratch sweep [--excuse <pid>:<start ticks>]... \
                     [--apply --expect-digest <digest>]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Claim {
    pub(crate) agent: String,
    pub(crate) objective: String,
    pub(crate) created_ms: i64,
    pub(crate) lease_until_ms: i64,
    pub(crate) build: Vec<String>,
}

impl Claim {
    pub(crate) fn line(&self) -> String {
        json!({
            "agent": self.agent,
            "objective": self.objective,
            "created_ms": self.created_ms,
            "lease_until_ms": self.lease_until_ms,
            "build": self.build,
        })
        .to_string()
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        let Value::Object(fields) = serde_json::from_str::<Value>(text.trim_end()).ok()? else {
            return None;
        };
        let mut keys: Vec<&str> = fields.keys().map(String::as_str).collect();
        keys.sort_unstable();
        if keys
            != [
                "agent",
                "build",
                "created_ms",
                "lease_until_ms",
                "objective",
            ]
        {
            return None;
        }
        let agent = fields["agent"].as_str().filter(|a| agent_ok(a))?;
        let objective = fields["objective"].as_str()?;
        let (mission, number) = crate::verify::parse_name(objective).ok()?;
        if crate::verify::name(mission, number) != objective {
            return None;
        }
        let build = fields["build"]
            .as_array()?
            .iter()
            .map(|p| p.as_str().filter(|p| build_path_ok(p)).map(str::to_string))
            .collect::<Option<Vec<_>>>()?;
        Some(Claim {
            agent: agent.to_string(),
            objective: objective.to_string(),
            created_ms: fields["created_ms"].as_i64()?,
            lease_until_ms: fields["lease_until_ms"].as_i64()?,
            build,
        })
    }

    pub(crate) fn pair(&self) -> Option<(i64, i64)> {
        crate::verify::parse_name(&self.objective).ok()
    }
}

fn agent_ok(agent: &str) -> bool {
    (1..=64).contains(&agent.len())
        && agent
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub(crate) fn build_path_ok(path: &str) -> bool {
    let path = Path::new(path);
    !path.as_os_str().is_empty()
        && path.components().all(|p| matches!(p, Component::Normal(_)))
        && path.file_name().is_some_and(|n| n == "target")
        && !path.to_string_lossy().contains("//")
}

pub(crate) fn claim_in(dir: &Path) -> Option<Claim> {
    let file = dir.join(OWNER_FILE);
    if !std::fs::symlink_metadata(&file).ok()?.is_file() {
        return None;
    }
    Claim::parse(&std::fs::read_to_string(&file).ok()?)
}

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    if rest.first().is_some_and(|v| v == "sweep") {
        return crate::scratch_sweep::command(&rest[1..]);
    }
    let (Some(verb), Some(dir)) = (rest.first(), rest.get(1)) else {
        return Err(USAGE.to_string());
    };
    let flags = Parsed::of(&rest[2..])?;
    let now = crate::verify::now_ms();
    let claim = match verb.as_str() {
        "claim" => claim(Path::new(dir), &flags, now)?,
        "renew" => {
            flags.only(&["lease-hours"])?;
            let hours = flags.lease_hours()?;
            change(Path::new(dir), |c| c.lease_until_ms = now + hours * HOUR_MS)?
        }
        "release" => {
            flags.only(&[])?;
            if gone(Path::new(dir)) {
                println!("{}", json!({ "gone": dir }));
                return Ok(0);
            }
            change(Path::new(dir), |c| c.lease_until_ms = now)?
        }
        other => return Err(format!("unknown scratch command {other}\n{USAGE}")),
    };
    println!("{}", claim.line());
    Ok(0)
}

#[derive(Debug, Default)]
struct Parsed {
    values: Vec<(String, String)>,
}

impl Parsed {
    fn of(words: &[String]) -> Result<Self, String> {
        let mut parsed = Parsed::default();
        let mut iter = words.iter();
        while let Some(word) = iter.next() {
            let Some(name) = word.strip_prefix("--") else {
                return Err(format!("unexpected argument {word}\n{USAGE}"));
            };
            let value = iter
                .next()
                .ok_or_else(|| format!("--{name} needs a value\n{USAGE}"))?;
            parsed.values.push((name.to_string(), value.clone()));
        }
        Ok(parsed)
    }

    fn only(&self, allowed: &[&str]) -> Result<(), String> {
        for (idx, (name, _)) in self.values.iter().enumerate() {
            if !allowed.contains(&name.as_str()) {
                return Err(format!("unknown flag --{name}\n{USAGE}"));
            }
            if name != "build" && self.values[..idx].iter().any(|(s, _)| s == name) {
                return Err(format!("--{name} is given twice"));
            }
        }
        Ok(())
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(s, _)| s == name)
            .map(|(_, v)| v.as_str())
    }

    fn all(&self, name: &str) -> Vec<&str> {
        self.values
            .iter()
            .filter(|(s, _)| s == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    fn lease_hours(&self) -> Result<i64, String> {
        let Some(text) = self.get("lease-hours") else {
            return Ok(LEASE_HOURS);
        };
        text.parse::<i64>()
            .ok()
            .filter(|h| (1..=MOST_HOURS).contains(h))
            .ok_or_else(|| {
                format!("--lease-hours is a whole number from 1 to {MOST_HOURS}, not '{text}'")
            })
    }
}

fn folder_refused(dir: &Path) -> Option<String> {
    if !dir.is_absolute() {
        return Some(format!(
            "{} is not an absolute path: name the folder by its absolute, resolved path",
            dir.display()
        ));
    }
    for part in dir.ancestors() {
        match std::fs::symlink_metadata(part) {
            Ok(m) if m.file_type().is_symlink() => {
                return Some(format!(
                    "{} is a symlink: a folder is never claimed through one",
                    part.display()
                ));
            }
            Ok(_) => {}
            Err(e) => return Some(format!("{}: {e}", part.display())),
        }
    }
    match std::fs::canonicalize(dir) {
        Ok(r) if r == dir && r.is_dir() => None,
        Ok(r) if r == dir => Some(format!("{} is not a directory", dir.display())),
        Ok(r) => Some(format!(
            "{} resolves to {}: name the folder by its absolute, resolved path",
            dir.display(),
            r.display()
        )),
        Err(e) => Some(format!("{}: {e}", dir.display())),
    }
}

fn build_refused(dir: &Path, path: &str) -> Option<String> {
    if !build_path_ok(path) {
        return Some(format!(
            "--build {path}: a build path is relative, of plain parts, ending in target"
        ));
    }
    let mut at = dir.to_path_buf();
    for part in Path::new(path).components() {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.file_type().is_symlink() => {
                return Some(format!("--build {path}: {} is a symlink", at.display()));
            }
            Ok(m) if !m.is_dir() => {
                return Some(format!(
                    "--build {path}: {} is not a directory",
                    at.display()
                ));
            }
            Ok(_) => {}
            Err(_) => return None,
        }
    }
    None
}

fn owner_now(dir: &Path) -> Result<Option<Claim>, String> {
    let file = dir.join(OWNER_FILE);
    let Ok(meta) = std::fs::symlink_metadata(&file) else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", file.display()));
    }
    let text = std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    Claim::parse(&text)
        .map(Some)
        .ok_or_else(|| format!("{} does not hold a claim", file.display()))
}

fn claim(dir: &Path, flags: &Parsed, now: i64) -> Result<Claim, String> {
    flags.only(&["agent", "objective", "build", "lease-hours"])?;
    let hours = flags.lease_hours()?;
    let agent = flags
        .get("agent")
        .ok_or_else(|| format!("--agent is required\n{USAGE}"))?;
    if !agent_ok(agent) {
        return Err(format!(
            "--agent is 1 to 64 letters, digits, '.', '_' and '-', not '{agent}'"
        ));
    }
    let objective = flags
        .get("objective")
        .ok_or_else(|| format!("--objective is required\n{USAGE}"))?;
    let (mission, number) = crate::verify::parse_name(objective)?;
    if let Some(why) = folder_refused(dir) {
        return Err(why);
    }
    let mut build = Vec::new();
    for path in flags.all("build") {
        if let Some(why) = build_refused(dir, path) {
            return Err(why);
        }
        if !build.iter().any(|s| s == path) {
            build.push(path.to_string());
        }
    }
    let _lock = lock(dir)?;
    if let Some(running) = owner_now(dir)?.filter(|c| c.lease_until_ms > now) {
        return Err(format!(
            "{} is claimed by {} for {} until {}: renew or release it",
            dir.display(),
            running.agent,
            running.objective,
            running.lease_until_ms
        ));
    }
    let claim = Claim {
        agent: agent.to_string(),
        objective: crate::verify::name(mission, number),
        created_ms: now,
        lease_until_ms: now + hours * HOUR_MS,
        build,
    };
    write(dir, &claim)?;
    Ok(claim)
}

struct OwnerLock(std::fs::File);

impl Drop for OwnerLock {
    fn drop(&mut self) {
        let _ = rustix::fs::flock(&self.0, FlockOperation::Unlock);
    }
}

fn lock(dir: &Path) -> Result<OwnerLock, String> {
    let path = dir.join(LOCK_FILE);
    let fd = rustix::fs::open(
        &path,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|e| format!("{}: {e}", path.display()))?;
    let file = std::fs::File::from(fd);
    rustix::fs::flock(&file, FlockOperation::LockExclusive)
        .map_err(|e| format!("flock {}: {e}", path.display()))?;
    Ok(OwnerLock(file))
}

pub(crate) fn gone(dir: &Path) -> bool {
    let Some(text) = dir.to_str() else {
        return false;
    };
    if !dir.is_absolute() || text.split('/').any(|p| p == "." || p == "..") {
        return false;
    }
    let mut at = PathBuf::from("/");
    for part in dir.components() {
        match part {
            Component::RootDir => continue,
            Component::Normal(name) => at.push(name),
            _ => return false,
        }
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.file_type().is_dir() => {}
            Ok(_) => return false,
            Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
        }
    }
    false
}

fn change(dir: &Path, apply: impl FnOnce(&mut Claim)) -> Result<Claim, String> {
    if let Some(why) = folder_refused(dir) {
        return Err(why);
    }
    let _lock = lock(dir)?;
    let mut claim = owner_now(dir)?.ok_or_else(|| format!("{} holds no claim", dir.display()))?;
    apply(&mut claim);
    write(dir, &claim)?;
    Ok(claim)
}

fn write(dir: &Path, claim: &Claim) -> Result<(), String> {
    let file = dir.join(OWNER_FILE);
    let tmp = dir.join(format!("{OWNER_FILE}.{}.tmp", std::process::id()));
    let mut made = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    made.write_all(format!("{}\n", claim.line()).as_bytes())
        .and_then(|()| std::fs::rename(&tmp, &file))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("{}: {e}", file.display())
        })
}

#[cfg(test)]
mod tests;
