//! A tool call's key input in a few words ([`tool_summary`]), and whether

use serde_json::Value;

use super::command::command_summary;
use super::plain::{COMMAND_WORDS, MORE, plain_host, plain_path, plain_word, plain_words};

/// The longest summary a `tool.started` keeps.
pub const TOOL_SUMMARY_CHARS: usize = 160;

fn summary_cut(text: &str) -> String {
    if text.chars().count() <= TOOL_SUMMARY_CHARS {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(TOOL_SUMMARY_CHARS - 1).collect();
    cut.push('…');
    cut
}

fn input_text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn first_input_text<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| input_text(input, key))
}

fn first_input_u64(input: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| input.get(key).and_then(Value::as_u64))
}

pub(super) fn sanitize_words_summary(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (words, _) = plain_words(trimmed, 2 * COMMAND_WORDS);
    Some(summary_cut(&crate::redact::redact(&words)))
}

fn web_fetch_host(url: &str) -> Option<String> {
    let redacted = crate::redact::redact(url);
    let url = redacted.as_str();
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host);
    plain_host(host).then(|| host.to_string())
}

fn line_range_suffix(input: &Value) -> String {
    let start_line = first_input_u64(input, &["StartLine", "start_line"]);
    let end_line = first_input_u64(input, &["EndLine", "end_line"]);
    if start_line.is_some() || end_line.is_some() {
        return match (start_line, end_line) {
            (Some(s), Some(e)) => format!(":{s}-{e}"),
            (Some(s), None) => format!(":{s}-"),
            (None, Some(e)) => format!(":1-{e}"),
            (None, None) => String::new(),
        };
    }
    let offset = input.get("offset").and_then(Value::as_u64);
    let limit = input.get("limit").and_then(Value::as_u64);
    match (offset, limit) {
        (Some(offset), Some(limit)) => {
            format!(
                ":{offset}-{}",
                offset.saturating_add(limit).saturating_sub(1)
            )
        }
        (Some(offset), None) => format!(":{offset}-"),
        (None, Some(limit)) => format!(":1-{limit}"),
        (None, None) => String::new(),
    }
}

fn grep_summary(pattern: &str, place: Option<&str>) -> (String, bool) {
    let plain = pattern.split_whitespace().all(plain_word);
    let shown = if plain {
        format!("\"{pattern}\"")
    } else {
        MORE.to_string()
    };
    match place {
        Some(place) => {
            let (place, complete) = plain_path(place);
            (format!("{shown} in {place}"), plain && complete)
        }
        None => (shown, plain),
    }
}

fn first_string_or_array_item<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| match input.get(key) {
        Some(Value::String(s)) => {
            let t = s.trim();
            (!t.is_empty()).then_some(t)
        }
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .find(|t| !t.is_empty()),
        _ => None,
    })
}

/// A tool call's key input in a few words, read from its `input` by tool,
pub fn tool_summary(tool: &str, input: Option<&Value>) -> Option<String> {
    let (text, _) = summary_text(tool, input?)?;
    Some(summary_cut(&crate::redact::redact(&text)))
}

fn whole_fields(tool: &str, input: &Value) -> bool {
    let allowed: &[&str] = match tool {
        "Bash" => &["command", "description", "timeout"],
        "Read" => &["file_path", "offset", "limit"],
        "read_file" => &["Path", "StartLine", "EndLine"],
        "list_dir" => &["DirectoryPath"],
        "Glob" => &["pattern", "path"],
        "Grep" if input.get("path").is_some() => &["pattern", "path"],
        "Grep" => &["pattern", "glob"],
        "WebSearch" => &["query"],
        _ => return false,
    };
    input
        .as_object()
        .is_some_and(|fields| fields.keys().all(|key| allowed.contains(&key.as_str())))
}

pub(super) fn tool_summary_whole(tool: &str, input: Option<&Value>) -> bool {
    let Some(input) = input else { return false };
    let Some((text, complete)) = summary_text(tool, input) else {
        return false;
    };
    complete
        && whole_fields(tool, input)
        && text.chars().count() <= TOOL_SUMMARY_CHARS
        && crate::redact::redact(&text) == text
}

fn grep_search_summary(input: &Value) -> Option<(String, bool)> {
    let pattern = first_input_text(input, &["Query", "query", "Pattern", "pattern"])?;
    let place = first_string_or_array_item(
        input,
        &[
            "SearchPath",
            "search_path",
            "path",
            "Path",
            "Includes",
            "includes",
        ],
    );
    let (shown, _) = grep_summary(pattern, place);
    Some((shown, false))
}

fn find_by_name_summary(input: &Value) -> Option<(String, bool)> {
    let pattern = first_input_text(input, &["Pattern", "pattern"]).map(plain_path);
    let dir = first_input_text(
        input,
        &[
            "SearchDirectory",
            "search_directory",
            "DirectoryPath",
            "path",
            "Path",
        ],
    )
    .map(plain_path);
    match (pattern, dir) {
        (Some((p, _)), Some((d, _))) => Some((format!("{p} in {d}"), false)),
        (Some((p, _)), None) => Some((p, false)),
        (None, Some((d, _))) => Some((d, false)),
        (None, None) => None,
    }
}

fn summary_text(tool: &str, input: &Value) -> Option<(String, bool)> {
    let summary = match tool {
        "Bash" => command_summary(input_text(input, "command")?),
        "Edit" | "MultiEdit" | "Write" => plain_path(input_text(input, "file_path")?),
        "edit_file"
        | "write_file"
        | "write_to_file"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "apply_patch" => {
            let (path, _) = plain_path(first_input_text(
                input,
                &["Path", "TargetFile", "AbsolutePath", "file_path", "path"],
            )?);
            (path, false)
        }
        "NotebookEdit" => plain_path(input_text(input, "notebook_path")?),
        "Read" | "read_file" | "view_file" | "view_file_outline" | "view_code_item" => {
            let file_key = first_input_text(
                input,
                &["file_path", "Path", "AbsolutePath", "File", "path"],
            )?;
            let (path, complete) = plain_path(file_key);
            let range = line_range_suffix(input);
            (format!("{path}{range}"), complete)
        }
        "Grep" => grep_summary(
            input_text(input, "pattern")?,
            input_text(input, "path").or_else(|| input_text(input, "glob")),
        ),
        "grep_search" => grep_search_summary(input)?,
        "Glob" => {
            let (pattern, pattern_whole) = plain_path(input_text(input, "pattern")?);
            match input_text(input, "path") {
                Some(path) => {
                    let (path, path_whole) = plain_path(path);
                    (format!("{pattern} in {path}"), pattern_whole && path_whole)
                }
                None => (pattern, pattern_whole),
            }
        }
        "find_by_name" => find_by_name_summary(input)?,
        "list_dir" | "LS" | "ls" => plain_path(first_input_text(
            input,
            &["DirectoryPath", "directory_path", "path", "Path"],
        )?),
        "Task" | "Agent" => plain_words(input_text(input, "description")?, 2 * COMMAND_WORDS),
        "invoke_subagent" => {
            let label = first_input_text(input, &["Role", "TypeName", "role", "type_name"])?;
            let (words, _) = plain_words(label, 2 * COMMAND_WORDS);
            (words, false)
        }
        "WebFetch" | "read_url_content" | "web_fetch" => {
            let host = web_fetch_host(first_input_text(input, &["url", "Url"])?)?;
            (host, false)
        }
        "WebSearch" | "search_web" | "web_search" => plain_words(
            first_input_text(input, &["query", "Query"])?,
            2 * COMMAND_WORDS,
        ),
        "TodoWrite" => {
            let items = input.get("todos").and_then(Value::as_array)?.len();
            (
                format!("{items} item{}", if items == 1 { "" } else { "s" }),
                false,
            )
        }
        _ => return None,
    };
    Some(summary)
}
