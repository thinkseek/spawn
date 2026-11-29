//! A tool call's key input in a few words ([`tool_summary`]), and whether
//! that summary is the whole input.

use serde_json::Value;

use super::command::command_summary;
use super::plain::{COMMAND_WORDS, MORE, plain_host, plain_path, plain_word, plain_words};

/// The longest summary a `tool.started` keeps.
pub const TOOL_SUMMARY_CHARS: usize = 160;

/// `text` shortened to [`TOOL_SUMMARY_CHARS`] characters, an ellipsis
/// marking a cut.
fn summary_cut(text: &str) -> String {
    if text.chars().count() <= TOOL_SUMMARY_CHARS {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(TOOL_SUMMARY_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// A string field of a tool call's input, trimmed and not empty.
fn input_text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// A tool call's key input in a few words, read from its `input` by tool,
/// held to words that cannot be a credential (`plain_word`): the store
/// must never keep a secret, and a list of secret shapes is never complete.
///
/// - Bash: the leading words of its first command, after its set-up
///   (`cd <dir> &&`, `NAME=value;`), at most `COMMAND_WORDS`, stopping at the
///   first flag, the first word holding `@ : = ' " ` $ \`, the first long
///   mix of letters and digits, and the command's end (`&&`, `|`, `;`):
///   `cargo test -p spawn-cli` keeps `cargo test …`. A variable the set-up
///   gave a program's path reads as that program (`$B` after
///   `B=/…/bin/spawn` is `spawn`).
/// - Edit, MultiEdit, Write, NotebookEdit, Read: the file's path up to its
///   first segment that is not a plain word (a Read with its line range).
/// - Grep: its pattern, when every word of it is plain, and where; Glob:
///   its pattern and where, bounded like a path.
/// - Task: its description's first words; WebSearch: its query's; both
///   bounded like a command.
/// - WebFetch: the URL's host alone, never its path (a bot's token, a
///   webhook's secret).
/// - TodoWrite: the count of its items.
///
/// None for any other tool or an input without the field. The redactor
/// still runs on what is kept, then the cut to [`TOOL_SUMMARY_CHARS`], and
/// the event's redaction runs again when it is stored.
pub fn tool_summary(tool: &str, input: Option<&Value>) -> Option<String> {
    let (text, _) = summary_text(tool, input?)?;
    Some(summary_cut(&crate::redact::redact(&text)))
}

/// The input fields a tool's summary says in full: a call whose input has
/// no other field is all in its summary. Bash's `description` and
/// `timeout` do not change what runs.
fn whole_fields(tool: &str, input: &Value) -> bool {
    let allowed: &[&str] = match tool {
        "Bash" => &["command", "description", "timeout"],
        "Read" => &["file_path", "offset", "limit"],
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

/// Is a tool call's summary its whole input? Only when the summary leaves
/// no field out (`whole_fields`), no word of it was left out (a command's
/// set-up included), and neither the redactor nor the cut changed it: then
/// two calls with the same summary are the same call. Edit, Write, Task,
/// WebFetch and TodoWrite summaries never are.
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

/// A tool call's summary before redaction and the cut, and whether it is
/// all of what it reads (no word or segment left out).
fn summary_text(tool: &str, input: &Value) -> Option<(String, bool)> {
    let summary = match tool {
        "Bash" => command_summary(input_text(input, "command")?),
        "Edit" | "MultiEdit" | "Write" => plain_path(input_text(input, "file_path")?),
        "NotebookEdit" => plain_path(input_text(input, "notebook_path")?),
        "Read" => {
            let (path, complete) = plain_path(input_text(input, "file_path")?);
            let offset = input.get("offset").and_then(Value::as_u64);
            let limit = input.get("limit").and_then(Value::as_u64);
            let range = match (offset, limit) {
                (Some(offset), Some(limit)) => format!(
                    ":{offset}-{}",
                    offset.saturating_add(limit).saturating_sub(1)
                ),
                (Some(offset), None) => format!(":{offset}-"),
                (None, Some(limit)) => format!(":1-{limit}"),
                (None, None) => String::new(),
            };
            (format!("{path}{range}"), complete)
        }
        "Grep" => {
            let pattern = input_text(input, "pattern")?;
            let plain = pattern.split_whitespace().all(plain_word);
            let shown = if plain {
                format!("\"{pattern}\"")
            } else {
                MORE.to_string()
            };
            match input_text(input, "path").or_else(|| input_text(input, "glob")) {
                Some(place) => {
                    let (place, complete) = plain_path(place);
                    (format!("{shown} in {place}"), plain && complete)
                }
                None => (shown, plain),
            }
        }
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
        "Task" | "Agent" => plain_words(input_text(input, "description")?, 2 * COMMAND_WORDS),
        "WebFetch" => {
            // The redactor first, while the scheme is there: a password
            // holding `/` or `@` then cannot pass for the host.
            let url = crate::redact::redact(input_text(input, "url")?);
            let url = url.as_str();
            let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
            let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
            let host = authority.rsplit('@').next().unwrap_or(authority);
            let host = host.split(':').next().unwrap_or(host);
            if !plain_host(host) {
                return None;
            }
            (host.to_string(), false)
        }
        "WebSearch" => plain_words(input_text(input, "query")?, 2 * COMMAND_WORDS),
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
