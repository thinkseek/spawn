//! Owner interventions parsed from `sync/queue.md` headings (`## lead-mac HH:MM — ...`).

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use serde_json::{Value, json};

use super::measure::Window;
use super::time::DAY_MS;

const OWNER_HOST: &str = "lead-mac";
const CAP: u64 = 4 * 1024 * 1024;
const MAX_OFFSET_MINUTES: i64 = 14 * 60;
const NEWEST_SLACK_MINUTES: i64 = 5;
const WRAP_MINUTES: i64 = 12 * 60;
const BACK_ACROSS_MIDNIGHT_MINUTES: i64 = 23 * 60 + 30;
const LINE_CHARS: usize = 120;
const MINUTE_MS: i64 = 60_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    pub(crate) path: PathBuf,
    pub(crate) offset_minutes: i64,
}

pub(crate) fn settings(ranges: Option<&str>) -> Option<Settings> {
    let value: Value = serde_json::from_str(ranges?).ok()?;
    let obs = value.get("observability")?;
    let path = PathBuf::from(obs.get("queue_file")?.as_str()?);
    if !path.is_absolute() {
        return None;
    }
    let offset_minutes = obs
        .get("queue_utc_offset_minutes")
        .and_then(Value::as_i64)
        .filter(|m| m.abs() <= MAX_OFFSET_MINUTES)
        .unwrap_or(0);
    Some(Settings {
        path,
        offset_minutes,
    })
}

struct Heading<'a> {
    who: &'a str,
    minute: i64,
    text: &'a str,
}

fn minute_of(token: &str) -> Option<i64> {
    let (h, m) = token.split_once(':')?;
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    if !(1..=2).contains(&h.len()) || m.len() != 2 || !digits(h) || !digits(m) {
        return None;
    }
    let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

fn heading(line: &str) -> Option<Heading<'_>> {
    let (who, rest) = line
        .strip_prefix("## ")?
        .trim_start()
        .split_once(char::is_whitespace)?;
    let rest = rest.trim_start();
    let (time, text) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let minute = minute_of(time)?;
    let t = text.trim_start();
    let text = t
        .strip_prefix('—')
        .or_else(|| t.strip_prefix('-'))
        .unwrap_or(t)
        .trim();
    Some(Heading { who, minute, text })
}

fn line_of(text: &str) -> String {
    let kept: Vec<char> = text.chars().filter(|c| !c.is_control()).collect();
    if kept.len() > LINE_CHARS {
        let mut s: String = kept[..LINE_CHARS].iter().collect();
        s.push('…');
        s
    } else {
        kept.into_iter().collect()
    }
}

pub(crate) fn posts(text: &str, offset_minutes: i64, window: Window, now_ms: i64) -> Vec<Value> {
    let offset_ms = offset_minutes * MINUTE_MS;
    let local_now = now_ms + offset_ms;
    let mut day = local_now.div_euclid(DAY_MS);
    let now_minute = local_now.rem_euclid(DAY_MS) / MINUTE_MS;
    let mut after: Option<i64> = None;
    let mut items = Vec::new();
    for h in text.lines().rev().filter_map(heading) {
        match after {
            None if h.minute - now_minute > NEWEST_SLACK_MINUTES => day -= 1,
            Some(later) if h.minute - later > WRAP_MINUTES => day -= 1,
            Some(later) if later - h.minute > BACK_ACROSS_MIDNIGHT_MINUTES => day += 1,
            _ => {}
        }
        after = Some(h.minute);
        if h.who != OWNER_HOST {
            continue;
        }
        let at_ms = day * DAY_MS + h.minute * MINUTE_MS - offset_ms;
        if at_ms < window.since || at_ms >= window.until {
            continue;
        }
        let owner = h
            .text
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| w.to_lowercase() == "owner");
        items.push(json!({
            "kind": if owner { "owner_decision" } else { "steering" },
            "at_ms": at_ms,
            "principal": OWNER_HOST,
            "agent": null,
            "session": null,
            "line": line_of(h.text),
            "commands": [],
            "attempts": null,
            "outcome": null,
            "source": "queue",
        }));
    }
    items
}

struct Kept {
    path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
    text: std::sync::Arc<str>,
}

static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

fn read_tail(path: &Path, len: u64, cap: u64) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    if len > cap {
        file.seek(SeekFrom::Start(len - cap))?;
        file.take(cap).read_to_end(&mut bytes)?;
        let start = bytes
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |i| i + 1);
        bytes.drain(..start);
    } else {
        file.read_to_end(&mut bytes)?;
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub(crate) fn text(path: &Path) -> std::io::Result<std::sync::Arc<str>> {
    text_capped(path, CAP)
}

fn text_capped(path: &Path, cap: u64) -> std::io::Result<std::sync::Arc<str>> {
    let meta = std::fs::metadata(path)?;
    let (len, modified) = (meta.len(), meta.modified().ok());
    let mut kept = KEPT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(k) = kept.as_ref()
        && k.path == path
        && k.len == len
        && k.modified == modified
    {
        return Ok(k.text.clone());
    }
    let text: std::sync::Arc<str> = read_tail(path, len, cap)?.into();
    *kept = Some(Kept {
        path: path.to_path_buf(),
        len,
        modified,
        text: text.clone(),
    });
    Ok(text)
}

pub(crate) fn read(settings: &Settings, window: Window, now_ms: i64) -> Vec<Value> {
    match text(&settings.path) {
        Ok(t) => posts(&t, settings.offset_minutes, window, now_ms),
        Err(e) => {
            eprintln!("interventions: the queue {}: {e}", settings.path.display());
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde_json::Value;

    use super::{Settings, Window, posts, settings, text_capped};
    use crate::scorecard::time::{DAY_MS, HOUR_MS};

    const MIN: i64 = 60_000;

    fn summary(items: &[Value], offset: i64, now_ms: i64) -> Vec<(String, i64, i64, String)> {
        let today = (now_ms + offset * MIN).div_euclid(DAY_MS);
        items
            .iter()
            .map(|item| {
                let local = item["at_ms"].as_i64().unwrap() + offset * MIN;
                (
                    item["kind"].as_str().unwrap().to_string(),
                    local.rem_euclid(DAY_MS) / MIN,
                    today - local.div_euclid(DAY_MS),
                    item["line"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    fn all() -> Window {
        Window {
            since: i64::MIN,
            until: i64::MAX,
        }
    }

    #[test]
    fn queue_posts_midnight_wrap_sanitization_settings_and_tail_cache_matrix() {
        let (offset, today) = (480, 20_406_i64);
        let now = today * DAY_MS + 10 * HOUR_MS - offset * MIN;
        let queue = "\
## lead-mac 23:56 — Owner: before midnight
## lead-mac 00:34 — after midnight
## lead-mac 08:00 — morning
## rev-b 09:10 — reviewer
## lead-mac 09:20 — the owner decides
";
        let got = summary(&posts(queue, offset, all(), now), offset, now);
        assert_eq!(
            got,
            vec![
                (
                    "owner_decision".into(),
                    9 * 60 + 20,
                    0,
                    "the owner decides".into()
                ),
                ("steering".into(), 8 * 60, 0, "morning".into()),
                ("steering".into(), 34, 0, "after midnight".into()),
                (
                    "owner_decision".into(),
                    23 * 60 + 56,
                    1,
                    "Owner: before midnight".into()
                ),
            ]
        );
        // Out-of-order stamp across midnight (29m -> day after, 31m -> day back).
        let now2 = (today + 1) * DAY_MS + (3 * 60 + 10) * MIN - offset * MIN;
        for (above, back) in [("00:14", 0), ("00:16", 1)] {
            let q = format!(
                "## lead-mac {above} — above\n## lead 23:45 — lead\n## lead-mac 03:00 — newest\n"
            );
            assert_eq!(
                summary(&posts(&q, offset, all(), now2), offset, now2)[1].2,
                back
            );
        }
        // Escape stripped & truncated at 120 chars + "…".
        let long = format!("## lead-mac 09:00 — x\u{1b}[31m {}\n", "y".repeat(200));
        let line = &summary(&posts(&long, offset, all(), now), offset, now)[0].3;
        assert!(line.ends_with('…') && line.chars().count() == 121 && !line.contains('\u{1b}'));

        // Settings validation.
        assert_eq!(
            settings(Some(
                r#"{"observability":{"queue_file":"/srv/q.md","queue_utc_offset_minutes":480}}"#
            )),
            Some(Settings {
                path: PathBuf::from("/srv/q.md"),
                offset_minutes: 480
            })
        );
        for none in [
            r#"{"ranges":{}}"#,
            r#"{"observability":{"queue_file":"rel/q.md"}}"#,
            "{bad",
        ] {
            assert_eq!(settings(Some(none)), None, "{none}");
        }

        // Tail cap + unchanged Arc cache + reload on change.
        let dir = std::env::temp_dir().join(format!("spawn-queue-posts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("queue.md");
        let filler = format!("{}\n", "z".repeat(99));
        let mut big = String::from("## lead-mac 01:00 — head\n");
        while big.len() <= 4 * 1024 * 1024 + 50 {
            big.push_str(&filler);
        }
        big.push_str("## lead-mac 02:00 — tail\n");
        std::fs::write(&path, &big).unwrap();
        let tailed = super::text(&path).unwrap();
        assert!(
            tailed.len() <= 4 * 1024 * 1024
                && !tailed.contains("head")
                && tailed.ends_with("tail\n")
        );
        std::fs::write(&path, "## lead-mac 01:00 — one\n").unwrap();
        let a = text_capped(&path, 1024).unwrap();
        let b = text_capped(&path, 1024).unwrap();
        assert!(std::sync::Arc::ptr_eq(&a, &b));
        std::fs::write(&path, "## lead-mac 01:00 — one\n## lead-mac 02:00 — two\n").unwrap();
        assert!(text_capped(&path, 1024).unwrap().contains("two"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
