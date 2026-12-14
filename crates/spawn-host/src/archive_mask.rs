//! Transcript archive credential mask built in memory from the location collector's
//! JSON places and descriptor stamps (`size`, `mtime_ns`, `dev`, `ino`, `ctime_ns`).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use spawn_core::mask::Mask;
use spawn_core::port::ArchiveMask;
use spawn_core::transcripts::ARCHIVE_MARKER;

use crate::home::Home;

const INSTALLED_DIR: &str = "/usr/local/lib/spawn/redact";
const COLLECTOR_LOADER: &str = "import importlib.util, json, os, sys\n\
spec = importlib.util.spec_from_file_location('secret_values', sys.argv[1])\n\
mod = importlib.util.module_from_spec(spec)\n\
spec.loader.exec_module(mod)\n\
print(json.dumps(mod.locate(os.path.expanduser('~'))))\n";
const TOOL_LIMIT: Duration = Duration::from_secs(30);
const REBUILD_AFTER: Duration = Duration::from_mins(10);
const SANDBOX_ONLY: &str = "SPAWN_ARCHIVE_LOCATIONS_TOOL is honoured only in a gate's \
    sandbox (SPAWN_GATE_SANDBOX=1): no location tool is run";

/// A stand-in tool accepted, and the roots it masks for: said by the loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandIn {
    /// Path to the stand-in location tool executable.
    pub tool: PathBuf,
    /// Canonicalized workspace/projects roots this stand-in masks for.
    pub roots: Vec<PathBuf>,
}

impl StandIn {
    /// The loop's warning line when a stand-in location tool is active.
    #[must_use]
    pub fn said(&self) -> String {
        let roots: Vec<String> = self.roots.iter().map(|r| r.display().to_string()).collect();
        format!(
            "spawn: WARNING: the transcript archive is masked by the stand-in location tool {} \
             (SPAWN_GATE_SANDBOX=1), not the installed collector, for the roots {}",
            self.tool.display(),
            roots.join(" and ")
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    size: u64,
    mtime_ns: i128,
    dev: u64,
    ino: u64,
    ctime_ns: i128,
}

fn ns(sec: i64, nsec: i64) -> i128 {
    i128::from(sec) * 1_000_000_000 + i128::from(nsec)
}

impl Stamp {
    fn of(m: &std::fs::Metadata) -> Self {
        Self {
            size: m.len(),
            mtime_ns: ns(m.mtime(), m.mtime_nsec()),
            dev: m.dev(),
            ino: m.ino(),
            ctime_ns: ns(m.ctime(), m.ctime_nsec()),
        }
    }

    fn from_json(source: &Value) -> Option<Self> {
        Some(Self {
            size: source.get("size")?.as_u64()?,
            mtime_ns: i128::from(source.get("mtime_ns")?.as_i64()?),
            dev: source.get("dev")?.as_u64()?,
            ino: source.get("ino")?.as_u64()?,
            ctime_ns: i128::from(source.get("ctime_ns")?.as_i64()?),
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Stamps {
    sources: Vec<(PathBuf, Stamp)>,
    accepted: Vec<PathBuf>,
    watch: Vec<(PathBuf, Option<i128>)>,
    probe: Vec<(PathBuf, bool)>,
}

impl Stamps {
    fn changed(&self) -> bool {
        self.sources
            .iter()
            .any(|(p, s)| std::fs::metadata(p).map_or(true, |m| Stamp::of(&m) != *s))
            || self.accepted.iter().any(|p| p.symlink_metadata().is_ok())
            || self.watch.iter().any(|(p, t)| {
                std::fs::metadata(p)
                    .ok()
                    .map(|m| ns(m.mtime(), m.mtime_nsec()))
                    != *t
            })
            || self.probe.iter().any(|(p, ex)| p.exists() != *ex)
    }
}

struct Kept {
    mask: Arc<Mask>,
    stamps: Stamps,
    built: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tool {
    Run(PathBuf),
    Collector(PathBuf),
    Refused(String),
}

fn resolve_installed_tool(installed_dir: &Path, exe_dir: Option<&Path>) -> Tool {
    for dir in std::iter::once(installed_dir).chain(exe_dir) {
        let emitter = dir.join("emit-locations.py");
        if emitter.is_file() {
            return Tool::Run(emitter);
        }
        let collector = dir.join("secret-values.py");
        if collector.is_file() {
            return Tool::Collector(collector);
        }
    }
    Tool::Run(installed_dir.join("emit-locations.py"))
}

/// Environment configuration for [`CollectorMask`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CollectorMaskConfig {
    /// Override stand-in collector executable (`SPAWN_ARCHIVE_LOCATIONS_TOOL`).
    pub tool: Option<PathBuf>,
    /// Sandbox marker (`SPAWN_GATE_SANDBOX`) allowing a stand-in collector.
    pub sandbox: Option<String>,
}

/// The credential mask built from the value collector's reported locations.
pub struct CollectorMask {
    tool: Tool,
    kept: Mutex<Option<Kept>>,
}

impl CollectorMask {
    /// Build a mask for `roots` configured explicitly from [`CollectorMaskConfig`].
    #[must_use]
    pub fn from_config(roots: &[PathBuf], config: &CollectorMaskConfig) -> (Self, Option<StandIn>) {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(Path::to_path_buf));
        let Some(tool) = config.tool.clone() else {
            return (
                Self {
                    tool: resolve_installed_tool(Path::new(INSTALLED_DIR), exe_dir.as_deref()),
                    kept: Mutex::new(None),
                },
                None,
            );
        };
        if config.sandbox.as_deref() != Some("1") {
            return (
                Self {
                    tool: Tool::Refused(SANDBOX_ONLY.to_string()),
                    kept: Mutex::new(None),
                },
                None,
            );
        }
        let home = Home::of_account();
        for root in roots {
            if let Some(why) = home.refuses(&judged(root), root) {
                return (
                    Self {
                        tool: Tool::Refused(format!(
                            "SPAWN_ARCHIVE_LOCATIONS_TOOL is refused for this loop: {why}; a \
                             stand-in serves only roots outside the account's home (or a tmpfs \
                             home, a gate's sandbox): no location tool is run"
                        )),
                        kept: Mutex::new(None),
                    },
                    None,
                );
            }
        }
        let stand_in = StandIn {
            tool: tool.clone(),
            roots: roots.to_vec(),
        };
        (
            Self {
                tool: Tool::Run(tool),
                kept: Mutex::new(None),
            },
            Some(stand_in),
        )
    }

    /// Verify the configured location tool is permitted, exists, and parses under `python3 -I -B`.
    pub fn preflight(&self) -> Result<(), String> {
        let path = match &self.tool {
            Tool::Refused(why) => return Err(why.clone()),
            Tool::Run(p) | Tool::Collector(p) => p,
        };
        if !path.is_file() {
            return Err(format!(
                "archive mask location tool {} is missing or not a regular file",
                path.display()
            ));
        }
        let status = Command::new("python3")
            .args([
                "-I",
                "-B",
                "-c",
                "import ast, sys; ast.parse(open(sys.argv[1], 'rb').read(), filename=sys.argv[1])",
            ])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|err| {
                format!(
                    "archive mask preflight could not run python3 on {}: {err}",
                    path.display()
                )
            })?;
        if !status.success() {
            return Err(format!(
                "archive mask location tool {} failed python3 syntax check ({status})",
                path.display()
            ));
        }
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Kept>> {
        self.kept
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn fresh(kept: &Kept) -> bool {
        kept.built.elapsed() < REBUILD_AFTER && !kept.stamps.changed()
    }
}

impl ArchiveMask for CollectorMask {
    fn mask(&self) -> Result<Arc<Mask>, String> {
        if let Tool::Refused(why) = &self.tool {
            return Err(why.clone());
        }
        let mut kept = self.lock();
        if let Some(held) = kept.as_ref()
            && Self::fresh(held)
        {
            return Ok(held.mask.clone());
        }
        *kept = None;
        let (values, stamps) = build(&run(&self.tool)?)?;
        let mask = Arc::new(Mask::new(&values, ARCHIVE_MARKER));
        *kept = Some(Kept {
            mask: mask.clone(),
            stamps,
            built: Instant::now(),
        });
        Ok(mask)
    }

    fn current(&self, mask: &Arc<Mask>) -> bool {
        self.lock()
            .as_ref()
            .is_some_and(|k| Arc::ptr_eq(&k.mask, mask) && Self::fresh(k))
    }
}

/// Loop roots reached through [`crate::beneath::Beneath`], pinned when using a stand-in tool.
pub struct LoopRoots {
    /// Root covering agent workspaces (`<workspace root>`), pinned when using a stand-in.
    pub workspace: crate::beneath::Beneath,
    /// Optional projects root (`<projects>`), pinned when using a stand-in.
    pub projects: Option<crate::beneath::Beneath>,
}

/// Resolve [`LoopRoots`] for `stand_in` (pinned when a stand-in is active).
pub fn loop_roots(
    stand_in: Option<&StandIn>,
    workspace_root: &Path,
    projects: &Path,
    home: &Home,
) -> Result<LoopRoots, String> {
    use crate::beneath::Beneath;
    match stand_in {
        None => Ok(LoopRoots {
            workspace: Beneath::new(workspace_root),
            projects: None,
        }),
        Some(_) => Ok(LoopRoots {
            workspace: Beneath::pinned(workspace_root, home)?,
            projects: Some(Beneath::pinned(projects, home)?),
        }),
    }
}

fn judged(root: &Path) -> PathBuf {
    let (mut base, mut rest) = (root.to_path_buf(), Vec::new());
    while !base.exists() {
        let (Some(parent), Some(name)) = (base.parent(), base.file_name()) else {
            break;
        };
        rest.push(name.to_os_string());
        base = parent.to_path_buf();
    }
    let mut out = std::fs::canonicalize(&base).unwrap_or(base);
    for name in rest.iter().rev() {
        out.push(name);
    }
    out
}

fn run(tool: &Tool) -> Result<Value, String> {
    let mut cmd = Command::new("python3");
    cmd.args(["-I", "-B"]);
    let shown = match tool {
        Tool::Run(p) => {
            cmd.arg(p);
            p.display().to_string()
        }
        Tool::Collector(p) => {
            cmd.arg("-c").arg(COLLECTOR_LOADER).arg(p);
            p.display().to_string()
        }
        Tool::Refused(why) => return Err(why.clone()),
    };
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("the location tool {shown} could not be run: {e}"))?;
    let mut stdout = child.stdout.take();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(s) = stdout.as_mut() {
            let _ = s.read_to_end(&mut bytes);
        }
        let _ = tx.send(bytes);
    });
    let deadline = Instant::now() + TOOL_LIMIT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "the location tool {shown} ran past {} s",
                    TOOL_LIMIT.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(format!("the location tool {shown}: {e}")),
        }
    };
    let bytes = rx
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| format!("the location tool {shown}'s answer did not end in time"))?;
    if !status.success() {
        return Err(format!("the location tool {shown} exited {status}"));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| format!("the location tool {shown} answered no JSON"))
}

fn paths(answer: &Value, name: &str) -> Vec<PathBuf> {
    answer[name]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().or_else(|| item["path"].as_str()))
        .map(PathBuf::from)
        .collect()
}

type Values = Vec<(String, Vec<u8>)>;

fn build(answer: &Value) -> Result<(Values, Stamps), String> {
    if !answer.is_object() || !answer["sources"].is_array() || !answer["entries"].is_array() {
        return Err("the location tool's answer is not {sources, entries, ...}".to_string());
    }
    if let Some(p) = paths(answer, "unreadable").first() {
        return Err(format!(
            "the location tool could not read {}: nothing is copied until it can",
            p.display()
        ));
    }
    if let Some(p) = paths(answer, "missing").first() {
        return Err(format!(
            "{} is missing (the location tool expects it): nothing is copied until it is there",
            p.display()
        ));
    }
    let mut stamps = Stamps::default();
    for source in answer["sources"].as_array().into_iter().flatten() {
        let path = PathBuf::from(source["path"].as_str().unwrap_or_default());
        let stamp = Stamp::from_json(source).ok_or_else(|| {
            format!(
                "the location tool gave {} without its whole stamp (size, mtime_ns, dev, ino, \
                 ctime_ns): an older collector, refused",
                path.display()
            )
        })?;
        stamps.sources.push((path, stamp));
    }
    stamps.accepted = paths(answer, "accepted_paths");
    if let Some(rel) = stamps.accepted.iter().find(|p| !p.is_absolute()) {
        return Err(format!(
            "the location tool's accepted path {} is not absolute",
            rel.display()
        ));
    }
    for w in answer["watch"].as_array().into_iter().flatten() {
        stamps.watch.push((
            PathBuf::from(w["path"].as_str().unwrap_or_default()),
            w["mtime_ns"].as_i64().map(i128::from),
        ));
    }
    for p in answer["probe"].as_array().into_iter().flatten() {
        stamps.probe.push((
            PathBuf::from(p["path"].as_str().unwrap_or_default()),
            p["exists"].as_bool().unwrap_or(false),
        ));
    }
    let mut read: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut values = Vec::new();
    for entry in answer["entries"].as_array().into_iter().flatten() {
        let path = PathBuf::from(entry["path"].as_str().unwrap_or_default());
        let bytes = if let Some((_, b)) = read.iter().find(|(at, _)| *at == path) {
            b.clone()
        } else {
            let stamp = stamps
                .sources
                .iter()
                .find(|(at, _)| *at == path)
                .map(|(_, s)| *s)
                .ok_or_else(|| {
                    format!(
                        "the location tool places a value in {} but gives no stamp of it",
                        path.display()
                    )
                })?;
            let b = read_stamped(&path, stamp)?;
            read.push((path.clone(), b.clone()));
            b
        };
        let name = entry["name"]
            .as_str()
            .filter(|n| !n.is_empty())
            .ok_or_else(|| format!("a place in {} has no name", path.display()))?;
        let text = place_text(&bytes, entry, &path)?;
        values.push((name.to_string(), value_at(&text, entry, &path)?));
    }
    Ok((values, stamps))
}

fn read_stamped(path: &Path, stamp: Stamp) -> Result<Vec<u8>, String> {
    let shown = path.display();
    let verify = |file: &std::fs::File| -> Result<(), String> {
        let meta = file.metadata().map_err(|e| format!("stat {shown}: {e}"))?;
        if Stamp::of(&meta) != stamp {
            return Err(format!(
                "{shown} is not the file the location tool read (its size, mtime, device, inode or \
                 ctime differs): the mask is built again"
            ));
        }
        Ok(())
    };
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("{shown}: cannot be read: {e}"))?;
    verify(&file)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| format!("{shown}: cannot be read: {e}"))?;
    verify(&file)?;
    Ok(bytes)
}

fn lines(bytes: &[u8]) -> Vec<&[u8]> {
    let (mut out, mut start, mut at) = (Vec::new(), 0, 0);
    while at < bytes.len() {
        match bytes[at] {
            b'\r' if bytes.get(at + 1) == Some(&b'\n') => {
                out.push(&bytes[start..at]);
                at += 2;
                start = at;
            }
            b'\r' | b'\n' | 0 => {
                out.push(&bytes[start..at]);
                at += 1;
                start = at;
            }
            _ => at += 1,
        }
    }
    out.push(&bytes[start..]);
    out
}

fn place_text(bytes: &[u8], entry: &Value, path: &Path) -> Result<Vec<u8>, String> {
    let shown = path.display();
    if let Some(number) = entry["line"].as_u64() {
        let all = lines(bytes);
        return usize::try_from(number)
            .ok()
            .and_then(|n| all.get(n))
            .map(|l| l.to_vec())
            .ok_or_else(|| format!("{shown} has no line {number} that the location tool places"));
    }
    let Some(pointer) = entry["ptr"].as_array() else {
        return Err(format!(
            "a place in {shown} names neither a line nor a pointer"
        ));
    };
    let doc: Value = serde_json::from_slice(bytes)
        .map_err(|_| format!("{shown} is not the JSON the location tool read"))?;
    let mut at = &doc;
    for step in pointer {
        let idx = step
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .ok_or_else(|| format!("a pointer into {shown} is not indexes"))?;
        at = match at {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                keys.get(idx).and_then(|k| map.get(*k))
            }
            Value::Array(items) => items.get(idx),
            _ => None,
        }
        .ok_or_else(|| format!("{shown} has no place at the pointer the location tool gives"))?;
    }
    at.as_str()
        .map(|s| s.as_bytes().to_vec())
        .ok_or_else(|| format!("the leaf the location tool places in {shown} is not a string"))
}

fn span<'a>(text: &'a [u8], place: &Value, path: &Path) -> Result<&'a [u8], String> {
    let bounds = place["span"]
        .as_array()
        .filter(|b| b.len() == 2)
        .and_then(|b| {
            Some((
                usize::try_from(b[0].as_u64()?).ok()?,
                usize::try_from(b[1].as_u64()?).ok()?,
            ))
        })
        .ok_or_else(|| format!("a place in {} has no span", path.display()))?;
    text.get(bounds.0..bounds.1)
        .ok_or_else(|| format!("a place in {} runs past its text", path.display()))
}

fn unquote(text: &[u8]) -> Vec<u8> {
    let hex = |b: u8| char::from(b).to_digit(16);
    let (mut out, mut at) = (Vec::with_capacity(text.len()), 0);
    while at < text.len() {
        if text[at] == b'%'
            && let (Some(hi), Some(lo)) = (
                text.get(at + 1).copied().and_then(hex),
                text.get(at + 2).copied().and_then(hex),
            )
        {
            out.push(u8::try_from(hi * 16 + lo).unwrap_or(0));
            at += 3;
        } else {
            out.push(text[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned().into_bytes()
}

fn value_at(text: &[u8], place: &Value, path: &Path) -> Result<Vec<u8>, String> {
    let shown = path.display();
    match place["t"].as_str().unwrap_or("raw") {
        "raw" => Ok(span(text, place, path)?.to_vec()),
        "pct" => {
            let decoded = unquote(span(text, place, path)?);
            match place.get("sub") {
                Some(sub) if !sub.is_null() => {
                    Ok(span(&decoded, &serde_json::json!({"span": sub}), path)?.to_vec())
                }
                _ => Ok(decoded),
            }
        }
        "short" => {
            let user = value_at(text, &place["user"], path)?;
            let password = value_at(text, &place["pw"], path)?;
            let pre = place["pre"].as_str().unwrap_or("").as_bytes();
            let post = place["post"].as_str().unwrap_or("").as_bytes();
            let pair = [user.as_slice(), b":", &password].concat();
            let middle = match place["form"].as_str().unwrap_or("pair") {
                "pair" => pair,
                "b64" => base64(&pair),
                "word" => password,
                other => {
                    return Err(format!(
                        "a short place in {shown} has the form {other:?}, which is not known"
                    ));
                }
            };
            Ok([pre, middle.as_slice(), post].concat())
        }
        other => Err(format!(
            "a place in {shown} has the transform {other:?}, which is not known"
        )),
    }
}

fn base64(bytes: &[u8]) -> Vec<u8> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                ALPHABET[((n >> (18 - 6 * i)) & 0x3f) as usize]
            } else {
                b'='
            });
        }
    }
    out
}
