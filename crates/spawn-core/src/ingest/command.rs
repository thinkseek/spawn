//! A Bash command's summary: its set-up taken off, then its leading plain

use super::plain::{COMMAND_WORDS, MORE, PROGRAM_ONLY, plain_word, with_more};

fn shell_value_len(text: &str) -> usize {
    let bytes = text.as_bytes();
    match bytes.first() {
        Some(b'$') if bytes.get(1) == Some(&b'(') => {
            let mut depth = 0usize;
            for (index, byte) in bytes.iter().enumerate() {
                match byte {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            return index + 1;
                        }
                    }
                    _ => {}
                }
            }
            bytes.len()
        }
        Some(quote @ (b'"' | b'\'')) => bytes[1..]
            .iter()
            .position(|byte| byte == quote)
            .map_or(bytes.len(), |close| close + 2),
        _ => bytes
            .iter()
            .position(|byte| byte.is_ascii_whitespace() || b";&|".contains(byte))
            .unwrap_or(bytes.len()),
    }
}

fn without_setup(line: &str) -> (&str, Vec<(String, String)>, bool) {
    let mut rest = line.trim_start();
    let mut programs = Vec::new();
    let mut dropped = false;
    loop {
        let (taken, after) = if let Some(dir) = rest.strip_prefix("cd ") {
            let dir = dir.trim_start();
            let len = shell_value_len(dir);
            (None, &dir[len..])
        } else {
            let name_len = rest
                .bytes()
                .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
                .count();
            if name_len == 0
                || rest.as_bytes()[0].is_ascii_digit()
                || rest.as_bytes().get(name_len) != Some(&b'=')
            {
                break;
            }
            let value = &rest[name_len + 1..];
            let len = shell_value_len(value);
            (Some((&rest[..name_len], &value[..len])), &value[len..])
        };
        let trimmed = after.trim_start();
        let next = if let Some(next) = trimmed.strip_prefix("&&") {
            next
        } else if let Some(next) = trimmed.strip_prefix(';') {
            next
        } else if taken.is_some() && trimmed.len() < after.len() {
            trimmed
        } else {
            break;
        };
        if next.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = taken
            && value.contains('/')
            && !value.contains(['"', '\'', '$', '`'])
            && let Some(program) = value.rsplit('/').next()
            && !program.is_empty()
        {
            programs.push((name.to_string(), program.to_string()));
        }
        rest = next.trim_start();
        dropped = true;
    }
    (rest, programs, dropped)
}

pub(super) fn command_summary(command: &str) -> (String, bool) {
    let mut lines = command
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let Some(first) = lines.next() else {
        return (MORE.to_string(), false);
    };
    let one_line = lines.next().is_none();
    let (rest, programs, dropped) = without_setup(first);
    let mut kept: Vec<String> = Vec::new();
    let mut words = rest.split_whitespace().peekable();
    while let Some(word) = words.peek() {
        if kept.len() == COMMAND_WORDS {
            break;
        }
        if let Some(program) = kept.first()
            && PROGRAM_ONLY.contains(&program.rsplit('/').next().unwrap_or(program))
        {
            break;
        }
        if word.contains([';', '|', '&', '<', '>', '(', ')', '#']) {
            break;
        }
        let variable = word
            .strip_prefix("${")
            .and_then(|name| name.strip_suffix('}'))
            .or_else(|| word.strip_prefix('$'));
        let word = match variable.and_then(|name| programs.iter().find(|(known, _)| known == name))
        {
            Some((_, program)) => program.as_str(),
            None => word,
        };
        if !plain_word(word) {
            break;
        }
        kept.push(word.to_string());
        words.next();
    }
    let left_out = words.peek().is_some();
    let whole = one_line && !dropped && !left_out && kept.join(" ") == rest.trim();
    (with_more(&kept.join(" "), left_out || !one_line), whole)
}
