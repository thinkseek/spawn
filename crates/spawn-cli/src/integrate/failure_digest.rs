//! Compact, structured failure digest extracted from gate output for `revise` feedback.

use std::collections::HashSet;
use std::fmt::Write as _;

use serde::Serialize;
use serde_json::{Value, json};
use spawn_core::redact::redact;

use super::{cut, host};

const MAX_ITEMS: usize = 8;
const MAX_RENDERED_LINES: usize = 28;
const FALLBACK_TAIL_LINES: usize = 10;
const LINE_CHARS: usize = 160;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ItemKind {
    FmtDrift,
    ClippyLint,
    RustError,
    TypeScriptError,
    TestFailure,
    MergeConflict,
    CheckFailure,
}

impl ItemKind {
    const fn label(self) -> &'static str {
        match self {
            Self::FmtDrift => "fmt",
            Self::ClippyLint => "clippy",
            Self::RustError => "rustc",
            Self::TypeScriptError => "tsc",
            Self::TestFailure => "test",
            Self::MergeConflict => "conflict",
            Self::CheckFailure => "check",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct DigestItem {
    pub(crate) kind: ItemKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) symbol: Option<String>,
    pub(crate) message: String,
    pub(crate) hint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct NormalizedExit {
    pub(crate) code: i32,
    pub(crate) class: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct FailureDigest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) scenario: Option<String>,
    pub(crate) exit: NormalizedExit,
    pub(crate) items: Vec<DigestItem>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) fallback_tail: Vec<String>,
}

impl FailureDigest {
    pub(crate) fn render(&self) -> String {
        let mut lines = Vec::new();
        let scenario = self.scenario.as_deref().unwrap_or("unknown");
        lines.push(format!(
            "- scenario: {scenario} (exit {} [{}])",
            self.exit.code, self.exit.class
        ));
        if self.items.is_empty() {
            if !self.fallback_tail.is_empty() {
                lines.push("- fallback (raw tail):".to_string());
                for raw in &self.fallback_tail {
                    lines.push(format!("  | {raw}"));
                }
            }
        } else {
            for item in &self.items {
                let mut head = format!("- [{}]", item.kind.label());
                if let Some(code) = &item.code {
                    let _ = write!(head, " {code}");
                }
                if let Some(loc) = &item.location {
                    let _ = write!(head, " at {loc}");
                }
                if let Some(sym) = &item.symbol {
                    let _ = write!(head, " ({sym})");
                }
                let _ = write!(head, ": {}", item.message);
                lines.push(cut(&head, LINE_CHARS).to_string());
                lines.push(cut(&format!("  hint: {}", item.hint), LINE_CHARS).to_string());
            }
        }
        if lines.len() > MAX_RENDERED_LINES {
            lines.truncate(MAX_RENDERED_LINES - 1);
            lines.push("- ... (truncated)".to_string());
        }
        lines.join("\n")
    }

    pub(crate) fn to_json(&self) -> Value {
        json!(self)
    }
}

pub(crate) fn normalize_exit_code(raw: Option<i32>, verdict_kind: &str) -> NormalizedExit {
    let (code, class) = match raw {
        Some(0) => (0, "ok"),
        Some(1) => (1, "rejected"),
        Some(3 | 124 | 137 | 143) => (3, "aborted"),
        Some(4 | 6) => (4, "host_fault"),
        Some(5) => (5, "no_room"),
        Some(_) if verdict_kind == "aborted" => (3, "aborted"),
        Some(_) if verdict_kind == "host_fault" => (4, "host_fault"),
        Some(_) if matches!(verdict_kind, "rejected" | "incompatible" | "conflict") => {
            (1, "rejected")
        }
        Some(other) => (other, "unknown"),
        None => match verdict_kind {
            "aborted" => (3, "aborted"),
            "host_fault" => (4, "host_fault"),
            "rejected" | "incompatible" | "conflict" => (1, "rejected"),
            _ => (1, "unknown"),
        },
    };
    NormalizedExit { code, class }
}

pub(crate) fn build(
    reason: &str,
    log: &str,
    verdict_kind: &str,
    explicit_exit: Option<i32>,
) -> FailureDigest {
    collect_digest(reason, log, verdict_kind, explicit_exit, Some(MAX_ITEMS))
}

/// Extract all structured failure items without `MAX_ITEMS` truncation, alongside
/// any fallback tail lines when no structured items matched.
pub(super) fn all_items(
    reason: &str,
    log: &str,
    verdict_kind: &str,
) -> (Vec<DigestItem>, Vec<String>) {
    let digest = collect_digest(reason, log, verdict_kind, None, None);
    (digest.items, digest.fallback_tail)
}

fn collect_digest(
    reason: &str,
    log: &str,
    verdict_kind: &str,
    explicit_exit: Option<i32>,
    max_items: Option<usize>,
) -> FailureDigest {
    let lines: Vec<String> = log.lines().map(strip_gate_prefix).collect();
    let scenario = detect_scenario(reason, &lines);
    let raw_exit = explicit_exit.or_else(|| detect_exit_code(reason, &lines));
    let exit = normalize_exit_code(raw_exit, verdict_kind);

    let mut items = Vec::new();
    let mut seen = HashSet::new();

    collect_merge_conflicts(&lines, &mut items, &mut seen, max_items);
    collect_fmt_drift(&lines, &mut items, &mut seen, max_items);
    collect_tsc_errors(&lines, &mut items, &mut seen, max_items);
    collect_rust_and_clippy(&lines, &mut items, &mut seen, max_items);
    collect_test_failures(log, &lines, &mut items, &mut seen, max_items);
    collect_blackbox_failures(&lines, &mut items, &mut seen, max_items);

    if let Some(limit) = max_items {
        items.truncate(limit);
    }

    let fallback_tail = if items.is_empty() {
        raw_tail_lines(&lines)
    } else {
        Vec::new()
    };

    FailureDigest {
        scenario,
        exit,
        items,
        fallback_tail,
    }
}

fn strip_gate_prefix(line: &str) -> String {
    let trimmed = line.trim_end();
    if let Some(rest) = trimmed.strip_prefix('|') {
        rest.strip_prefix(' ').unwrap_or(rest).to_string()
    } else {
        trimmed.to_string()
    }
}

fn push_item(
    items: &mut Vec<DigestItem>,
    seen: &mut HashSet<String>,
    item: DigestItem,
    max_items: Option<usize>,
) {
    if max_items.is_some_and(|limit| items.len() >= limit) {
        return;
    }
    let key = format!(
        "{:?}|{:?}|{:?}|{:?}|{}",
        item.kind, item.code, item.location, item.symbol, item.message
    );
    if seen.insert(key) {
        items.push(item);
    }
}

fn clean_text(raw: &str, max_chars: usize) -> String {
    let redacted = redact(raw.trim());
    cut(&redacted, max_chars).to_string()
}

fn detect_scenario(reason: &str, lines: &[String]) -> Option<String> {
    for line in lines.iter().rev() {
        if let Some(rest) = line.strip_prefix("stage gate rejected ")
            && !line.ends_with(" total")
            && let Some((_, after_ms)) = rest.split_once(' ')
            && let Some((_, after_colon)) = after_ms.split_once(": ")
            && let Some((scenario, _)) = after_colon.split_once(" must")
        {
            let s = scenario.trim();
            if !s.is_empty() && !s.contains(char::is_whitespace) {
                return Some(s.to_string());
            }
        }
        if let Some(rest) = line.strip_prefix("== ")
            && let Some((_, after_colon)) = rest.split_once(": ")
            && let Some((scenario, _)) = after_colon.split_once(" must")
        {
            let s = scenario.trim();
            if !s.is_empty() && !s.contains(char::is_whitespace) {
                return Some(s.to_string());
            }
        }
    }
    let r = reason.trim();
    if let Some(rest) = r.strip_prefix("regression:") {
        let candidate = rest.split_whitespace().next().unwrap_or_default();
        if !candidate.is_empty() {
            return Some(candidate.to_string());
        }
    }
    if r.contains("fmt") || lines.iter().any(|l| l.starts_with("Diff in ")) {
        return Some("fmt".to_string());
    }
    if r.contains("conflict") || lines.iter().any(|l| l.starts_with("CONFLICT (")) {
        return Some("merge_conflict".to_string());
    }
    None
}

fn detect_exit_code(reason: &str, lines: &[String]) -> Option<i32> {
    for source in lines
        .iter()
        .rev()
        .map(String::as_str)
        .chain(std::iter::once(reason))
    {
        for marker in ["exit code ", "exit status: ", "exited "] {
            if let Some((_, after)) = source.rsplit_once(marker) {
                let digits: String = after
                    .trim_start()
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '-')
                    .collect();
                if let Ok(code) = digits.parse::<i32>() {
                    return Some(code);
                }
            }
        }
    }
    None
}

fn collect_merge_conflicts(
    lines: &[String],
    items: &mut Vec<DigestItem>,
    seen: &mut HashSet<String>,
    max_items: Option<usize>,
) {
    for line in lines {
        if let Some(rest) = line.strip_prefix("CONFLICT (")
            && let Some((_, detail)) = rest.split_once("): ")
        {
            let file = detail
                .strip_prefix("Merge conflict in ")
                .unwrap_or(detail)
                .trim();
            let loc = (!file.is_empty()).then(|| clean_text(file, 100));
            let hint = match &loc {
                Some(path) => format!("resolve merge conflict in `{path}` and commit"),
                None => "resolve merge conflict markers and commit".to_string(),
            };
            push_item(
                items,
                seen,
                DigestItem {
                    kind: ItemKind::MergeConflict,
                    code: Some("CONFLICT".to_string()),
                    location: loc,
                    symbol: None,
                    message: clean_text(line, 120),
                    hint,
                },
                max_items,
            );
        }
    }
}

fn collect_fmt_drift(
    lines: &[String],
    items: &mut Vec<DigestItem>,
    seen: &mut HashSet<String>,
    max_items: Option<usize>,
) {
    let mut found_diff = false;
    for line in lines {
        if let Some(rest) = line.strip_prefix("Diff in ")
            && let Some((file, at_line)) = rest.split_once(" at line ")
        {
            found_diff = true;
            let line_no = at_line.trim_end_matches(':').trim();
            let loc = format!("{}:{line_no}", file.trim());
            push_item(
                items,
                seen,
                DigestItem {
                    kind: ItemKind::FmtDrift,
                    code: Some("fmt".to_string()),
                    location: Some(loc.clone()),
                    symbol: None,
                    message: "formatting drift".to_string(),
                    hint: format!("run `cargo fmt --all` (drift at {loc})"),
                },
                max_items,
            );
        }
    }
    if !found_diff
        && lines
            .iter()
            .any(|l| l.contains("FAIL: fmt") || l.contains("cargo fmt --all -- --check"))
    {
        push_item(
            items,
            seen,
            DigestItem {
                kind: ItemKind::FmtDrift,
                code: Some("fmt".to_string()),
                location: None,
                symbol: None,
                message: "rustfmt check failed".to_string(),
                hint: "run `cargo fmt --all` and commit formatting".to_string(),
            },
            max_items,
        );
    }
}

fn collect_tsc_errors(
    lines: &[String],
    items: &mut Vec<DigestItem>,
    seen: &mut HashSet<String>,
    max_items: Option<usize>,
) {
    for line in lines {
        if let Some((loc, code, msg)) = parse_tsc_line(line) {
            let hint = tsc_hint(&code, &loc, &msg);
            push_item(
                items,
                seen,
                DigestItem {
                    kind: ItemKind::TypeScriptError,
                    code: Some(code),
                    location: Some(loc),
                    symbol: extract_backtick_or_quoted(&msg),
                    message: clean_text(&msg, 120),
                    hint,
                },
                max_items,
            );
        }
    }
}

fn parse_tsc_line(line: &str) -> Option<(String, String, String)> {
    // Format A: path/file.ts(12,34): error TS2556: ...
    if let Some((before, after)) = line.split_once("): error TS")
        && let Some((file, coords)) = before.rsplit_once('(')
        && let Some((line_no, _col)) = coords.split_once(',')
        && let Some((digits, msg)) = after.split_once(": ")
        && !file.trim().is_empty()
        && line_no.trim().bytes().all(|b| b.is_ascii_digit())
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        return Some((
            format!("{}:{}", file.trim(), line_no.trim()),
            format!("TS{digits}"),
            msg.trim().to_string(),
        ));
    }
    // Format B: path/file.ts:12:34 - error TS2556: ...
    if let Some((loc_part, after)) = line.split_once(" - error TS")
        && let Some((digits, msg)) = after.split_once(": ")
        && digits.bytes().all(|b| b.is_ascii_digit())
    {
        let mut parts = loc_part.rsplitn(3, ':');
        let _col = parts.next()?;
        let line_no = parts.next()?;
        let file = parts.next()?;
        if !file.trim().is_empty() && line_no.bytes().all(|b| b.is_ascii_digit()) {
            return Some((
                format!("{}:{line_no}", file.trim()),
                format!("TS{digits}"),
                msg.trim().to_string(),
            ));
        }
    }
    None
}

fn tsc_hint(code: &str, loc: &str, msg: &str) -> String {
    match code {
        "TS2556" => format!("fix spread arguments at call site ({loc})"),
        "TS2305" | "TS2307" | "TS2724" => {
            let sym = msg
                .split_once("exported member '")
                .and_then(|(_, r)| r.split_once('\''))
                .map(|(name, _)| name.to_string())
                .or_else(|| extract_backtick_or_quoted(msg));
            match sym {
                Some(sym) => format!("export or fix import `{sym}` at {loc}"),
                None => format!("fix missing export/module at {loc}"),
            }
        }
        "TS2322" | "TS2345" => format!("fix type mismatch at {loc}"),
        _ => format!("fix {code} at {loc}"),
    }
}

fn collect_rust_and_clippy(
    lines: &[String],
    items: &mut Vec<DigestItem>,
    seen: &mut HashSet<String>,
    max_items: Option<usize>,
) {
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if let Some(after_e) = trimmed.strip_prefix("error[E")
            && let Some((code_digits, msg)) = after_e.split_once("]: ")
            && code_digits.bytes().all(|b| b.is_ascii_digit())
        {
            let code = format!("E{code_digits}");
            let loc = find_arrow_location(&lines[idx + 1..]);
            let sym = extract_backtick_or_quoted(msg);
            let hint = rust_error_hint(&code, loc.as_deref(), sym.as_deref(), msg);
            push_item(
                items,
                seen,
                DigestItem {
                    kind: ItemKind::RustError,
                    code: Some(code),
                    location: loc,
                    symbol: sym,
                    message: clean_text(msg, 120),
                    hint,
                },
                max_items,
            );
            continue;
        }

        if let Some(msg) = trimmed
            .strip_prefix("error: ")
            .or_else(|| trimmed.strip_prefix("warning: "))
        {
            let clippy_lint = extract_clippy_lint(&lines[idx..]);
            if let Some(lint) = clippy_lint {
                let loc = find_arrow_location(&lines[idx + 1..]);
                let hint = match (&loc, lint.as_str()) {
                    (Some(l), "clippy::too_many_lines") => {
                        format!("split helper or shorten function at {l}")
                    }
                    (Some(l), _) => format!("fix `{lint}` at {l}"),
                    (None, _) => format!("fix `{lint}`"),
                };
                push_item(
                    items,
                    seen,
                    DigestItem {
                        kind: ItemKind::ClippyLint,
                        code: Some(lint),
                        location: loc,
                        symbol: None,
                        message: clean_text(msg, 120),
                        hint,
                    },
                    max_items,
                );
            }
        }
    }
}

fn find_arrow_location(following: &[String]) -> Option<String> {
    for line in following.iter().take(4) {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix("--> ") {
            let mut parts = rest.trim().rsplitn(2, ':');
            let _col = parts.next();
            if let Some(file_line) = parts.next()
                && file_line.contains(':')
            {
                return Some(file_line.to_string());
            }
            return Some(rest.trim().to_string());
        }
    }
    None
}

fn extract_clippy_lint(window: &[String]) -> Option<String> {
    for line in window.iter().take(6) {
        if let Some(pos) = line.find("clippy::") {
            let rest = &line[pos..];
            let lint: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-' || *c == ':')
                .collect::<String>()
                .replace('-', "_");
            if lint.len() > "clippy::".len() {
                return Some(lint);
            }
        }
    }
    None
}

fn rust_error_hint(code: &str, loc: Option<&str>, sym: Option<&str>, msg: &str) -> String {
    let at = loc.map_or_else(String::new, |l| format!(" at {l}"));
    if (code == "E0432" || code == "E0433" || code == "E0425" || msg.contains("no `"))
        && let Some(name) = sym
    {
        return format!("export or import `{name}`{at}");
    }
    format!("fix Rust {code}{at}")
}

fn collect_test_failures(
    raw_log: &str,
    lines: &[String],
    items: &mut Vec<DigestItem>,
    seen: &mut HashSet<String>,
    max_items: Option<usize>,
) {
    for failure in host::check_tests_failures(raw_log) {
        let loc = extract_panic_location(&failure.message);
        let hint = match &loc {
            Some(l) => format!("fix failing test `{}` at {l}", failure.test),
            None => format!("fix failing test `{}`", failure.test),
        };
        push_item(
            items,
            seen,
            DigestItem {
                kind: ItemKind::TestFailure,
                code: None,
                location: loc,
                symbol: Some(failure.test.clone()),
                message: clean_text(&host::first_line(&failure.message), 120),
                hint,
            },
            max_items,
        );
    }

    for line in lines {
        if let Some(rest) = line.strip_prefix("FAILED ")
            && let Some((test_name, msg)) = rest
                .split_once(": ")
                .or_else(|| rest.trim_end().strip_suffix(':').map(|t| (t, "")))
            && !test_name.trim().is_empty()
            && !test_name.trim().contains(char::is_whitespace)
        {
            let name = test_name.trim();
            let loc = extract_panic_location(msg);
            let hint = match &loc {
                Some(l) => format!("fix failing test `{name}` at {l}"),
                None => format!("fix failing test `{name}`"),
            };
            push_item(
                items,
                seen,
                DigestItem {
                    kind: ItemKind::TestFailure,
                    code: None,
                    location: loc,
                    symbol: Some(name.to_string()),
                    message: clean_text(&host::first_line(msg), 120),
                    hint,
                },
                max_items,
            );
        } else if let Some(rest) = line.strip_prefix("test ")
            && let Some(test_name) = rest.strip_suffix(" ... FAILED")
        {
            let name = test_name.trim();
            if !name.is_empty() {
                push_item(
                    items,
                    seen,
                    DigestItem {
                        kind: ItemKind::TestFailure,
                        code: None,
                        location: None,
                        symbol: Some(name.to_string()),
                        message: "test failed".to_string(),
                        hint: format!("fix failing test `{name}`"),
                    },
                    max_items,
                );
            }
        } else if let Some(rest) = line.strip_prefix("thread '")
            && let Some((name, after)) = rest.split_once('\'')
            && after.contains("panicked at")
        {
            let loc = extract_panic_location(after);
            let hint = match &loc {
                Some(l) => format!("fix panic in `{name}` at {l}"),
                None => format!("fix panic in `{name}`"),
            };
            push_item(
                items,
                seen,
                DigestItem {
                    kind: ItemKind::TestFailure,
                    code: None,
                    location: loc,
                    symbol: Some(name.to_string()),
                    message: clean_text(after.trim(), 120),
                    hint,
                },
                max_items,
            );
        }
    }
}

fn extract_panic_location(text: &str) -> Option<String> {
    let (_, after) = text.split_once("panicked at ").unwrap_or(("", text));
    for token in after.split_whitespace() {
        let trimmed = token.trim_end_matches(':');
        let mut parts = trimmed.rsplitn(3, ':');
        let _col = parts.next();
        if let Some(line_no) = parts.next()
            && let Some(file) = parts.next()
            && line_no.bytes().all(|b| b.is_ascii_digit())
            && (file.contains('/')
                || std::path::Path::new(file)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("rs")))
        {
            return Some(format!("{file}:{line_no}"));
        }
    }
    None
}

fn collect_blackbox_failures(
    lines: &[String],
    items: &mut Vec<DigestItem>,
    seen: &mut HashSet<String>,
    max_items: Option<usize>,
) {
    for line in lines {
        if let Some(msg) = line.strip_prefix("blackbox: ") {
            let clean = clean_text(msg, 120);
            if !clean.is_empty() {
                push_item(
                    items,
                    seen,
                    DigestItem {
                        kind: ItemKind::CheckFailure,
                        code: None,
                        location: None,
                        symbol: None,
                        message: clean.clone(),
                        hint: format!("fix failing blackbox check: {clean}"),
                    },
                    max_items,
                );
            }
        }
    }
}

fn extract_backtick_or_quoted(text: &str) -> Option<String> {
    for (open, close) in [('`', '`'), ('\'', '\''), ('"', '"')] {
        if let Some((_, rest)) = text.split_once(open)
            && let Some((inner, _)) = rest.split_once(close)
        {
            let trimmed = inner.trim();
            if !trimmed.is_empty() && trimmed.len() <= 64 {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn raw_tail_lines(lines: &[String]) -> Vec<String> {
    let non_empty: Vec<String> = lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with("{\"verdict\":"))
        .map(|l| clean_text(l, LINE_CHARS))
        .collect();
    let skip = non_empty.len().saturating_sub(FALLBACK_TAIL_LINES);
    non_empty.into_iter().skip(skip).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_fmt_drift_fixture() {
        let log = "| == regression: check-fmt.sh must pass\n\
                   | Diff in crates/spawn-cli/src/missions.rs at line 42:\n\
                   | stage gate rejected 400ms regression: check-fmt.sh must pass\n";
        let d = build(
            "regression: check-fmt.sh fails on the candidate",
            log,
            "rejected",
            None,
        );
        assert_eq!(d.scenario.as_deref(), Some("check-fmt.sh"));
        assert_eq!(
            d.exit,
            NormalizedExit {
                code: 1,
                class: "rejected"
            }
        );
        assert_eq!(d.items.len(), 1);
        assert_eq!(d.items[0].kind, ItemKind::FmtDrift);
        assert_eq!(
            d.items[0].location.as_deref(),
            Some("crates/spawn-cli/src/missions.rs:42")
        );
        assert!(d.items[0].hint.contains("cargo fmt --all"));
        let rendered = d.render();
        assert!(rendered.lines().count() <= MAX_RENDERED_LINES);
    }

    #[test]
    fn digest_clippy_fixture() {
        let log = "| == regression: check-clippy.sh must pass\n\
                   | error: this function has too many lines (120/100)\n\
                   |   --> crates/spawn-cli/src/serve.rs:501:1\n\
                   |    |\n\
                   |    = help: for further information visit https://rust-lang.github.io/rust-clippy/master/index.html#too_many_lines\n\
                   |    = note: `-D clippy::too-many-lines` implied by `-D warnings`\n\
                   | stage gate rejected 1200ms regression: check-clippy.sh must pass\n";
        let d = build(
            "regression: check-clippy.sh fails on the candidate",
            log,
            "rejected",
            None,
        );
        assert_eq!(d.scenario.as_deref(), Some("check-clippy.sh"));
        assert_eq!(d.items.len(), 1);
        assert_eq!(d.items[0].kind, ItemKind::ClippyLint);
        assert_eq!(d.items[0].code.as_deref(), Some("clippy::too_many_lines"));
        assert_eq!(
            d.items[0].location.as_deref(),
            Some("crates/spawn-cli/src/serve.rs:501")
        );
    }

    #[test]
    fn digest_tsc_ts2556_and_missing_export_fixture() {
        let log = "| == regression: check-web.sh must pass\n\
                   | web/src/views/MissionsView.tsx(88,15): error TS2556: A spread argument must either have a tuple type or be passed to a rest parameter.\n\
                   | web/src/App.tsx:12:9 - error TS2305: Module '\"./api\"' has no exported member 'MissionLoopHealth'.\n\
                   | stage gate rejected 900ms regression: check-web.sh must pass\n";
        let d = build(
            "regression: check-web.sh fails on the candidate",
            log,
            "rejected",
            None,
        );
        assert_eq!(d.scenario.as_deref(), Some("check-web.sh"));
        assert_eq!(d.items.len(), 2);
        assert_eq!(d.items[0].code.as_deref(), Some("TS2556"));
        assert_eq!(
            d.items[0].location.as_deref(),
            Some("web/src/views/MissionsView.tsx:88")
        );
        assert!(d.items[0].hint.contains("spread arguments"));
        assert_eq!(d.items[1].code.as_deref(), Some("TS2305"));
        assert!(d.items[1].hint.contains("MissionLoopHealth"));
    }

    #[test]
    fn digest_rust_error_and_test_failure_fixture() {
        let log = "| == regression: check-tests.sh must pass\n\
                   | error[E0432]: unresolved import `crate::missions::loop_health`\n\
                   |   --> crates/spawn-cli/src/serve.rs:50:5\n\
                   | FAILED bb::alpha::adds_up: assertion failed\n\
                   | thread 'missions::tests::status_json' panicked at crates/spawn-cli/src/missions.rs:910:9:\n\
                   | stage gate rejected 2200ms regression: check-tests.sh must pass\n";
        let d = build(
            "regression: check-tests.sh fails on the candidate",
            log,
            "rejected",
            None,
        );
        assert_eq!(d.scenario.as_deref(), Some("check-tests.sh"));
        assert!(
            d.items
                .iter()
                .any(|i| i.kind == ItemKind::RustError && i.code.as_deref() == Some("E0432"))
        );
        assert!(d.items.iter().any(|i| i.kind == ItemKind::TestFailure
            && i.symbol.as_deref() == Some("bb::alpha::adds_up")));
        assert!(d.items.iter().any(|i| i.kind == ItemKind::TestFailure
            && i.symbol.as_deref() == Some("missions::tests::status_json")));
    }

    #[test]
    fn digest_merge_conflict_fixture() {
        let log = "Auto-merging crates/spawn-cli/src/serve.rs\n\
                   CONFLICT (content): Merge conflict in crates/spawn-cli/src/serve.rs\n\
                   Automatic merge failed; fix conflicts and then commit the result.\n";
        let d = build("merge conflict", log, "conflict", None);
        assert_eq!(d.scenario.as_deref(), Some("merge_conflict"));
        assert_eq!(d.items.len(), 1);
        assert_eq!(d.items[0].kind, ItemKind::MergeConflict);
        assert_eq!(
            d.items[0].location.as_deref(),
            Some("crates/spawn-cli/src/serve.rs")
        );
        assert!(d.items[0].hint.contains("resolve merge conflict"));
    }

    #[test]
    fn digest_unparseable_raw_falls_back_deterministically() {
        let log = "line one\nline two\nsomething opaque failed with exit code 137\n";
        let d = build("gate failed", log, "aborted", None);
        assert_eq!(
            d.exit,
            NormalizedExit {
                code: 3,
                class: "aborted"
            }
        );
        assert!(d.items.is_empty());
        assert_eq!(d.fallback_tail.len(), 3);
        let rendered = d.render();
        assert!(rendered.contains("fallback (raw tail):"));
        assert!(rendered.lines().count() <= MAX_RENDERED_LINES);
    }

    #[test]
    fn normalize_exit_codes_consistent() {
        assert_eq!(
            normalize_exit_code(Some(0), "accepted"),
            NormalizedExit {
                code: 0,
                class: "ok"
            }
        );
        assert_eq!(
            normalize_exit_code(Some(1), "rejected"),
            NormalizedExit {
                code: 1,
                class: "rejected"
            }
        );
        assert_eq!(
            normalize_exit_code(Some(124), "aborted"),
            NormalizedExit {
                code: 3,
                class: "aborted"
            }
        );
        assert_eq!(
            normalize_exit_code(Some(6), "host_fault"),
            NormalizedExit {
                code: 4,
                class: "host_fault"
            }
        );
        assert_eq!(
            normalize_exit_code(Some(5), "no_room"),
            NormalizedExit {
                code: 5,
                class: "no_room"
            }
        );
        assert_eq!(
            normalize_exit_code(Some(42), "unknown"),
            NormalizedExit {
                code: 42,
                class: "unknown"
            }
        );
    }
}
