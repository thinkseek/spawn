//! `spawn mask` and `spawn mask-hook`: fail-closed secret masking via [`spawn_core::mask::Mask`].

use std::io::Read;
use std::path::Path;

use serde_json::{Value, json};
use spawn_core::mask::Mask;

const SHORTEST_VALUE: usize = 8;
const MARKER: &str = "SECRET";

pub(crate) fn read_values(path: &Path) -> Result<Vec<(String, Vec<u8>)>, String> {
    use std::os::unix::fs::PermissionsExt as _;
    let shown = path.display();
    let meta = std::fs::metadata(path).map_err(|e| format!("{shown}: cannot read: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{shown}: not a file"));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(format!("{shown}: has group or world access (chmod 600)"));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("{shown}: cannot read: {e}"))?;
    let mut values = Vec::new();
    for (i, line) in bytes.split(|&b| b == b'\n').enumerate() {
        let num = i + 1;
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() || line.starts_with(b"#") {
            continue;
        }
        let Some(eq) = line.iter().position(|&b| b == b'=') else {
            return Err(format!("{shown}: line {num}: not NAME=value"));
        };
        let (name, val) = (&line[..eq], &line[eq + 1..]);
        if name.is_empty()
            || !name
                .iter()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_')
        {
            return Err(format!("{shown}: line {num}: not NAME=value"));
        }
        if val.len() < SHORTEST_VALUE {
            return Err(format!(
                "{shown}: line {num}: a value shorter than {SHORTEST_VALUE} bytes"
            ));
        }
        values.push((String::from_utf8_lossy(name).into_owned(), val.to_vec()));
    }
    if values.is_empty() {
        return Err(format!("{shown}: names no value"));
    }
    Ok(values)
}

fn values_flag(arguments: &[String], usage: &str) -> Result<String, String> {
    match arguments {
        [flag, path] if flag == "--values" => Ok(path.clone()),
        _ => Err(usage.to_string()),
    }
}

pub(crate) const MASK_USAGE: &str = "usage: spawn mask --values <file>\n\
    stdin to stdout with every known form of each value (plain, JSON-escaped, URL-encoded,\n\
    base64, hex) replaced by [SECRET:NAME]. Not masked: a value transformed another way,\n\
    such as base64 wrapped across lines (MIME, 76 columns), reversed, split or encrypted.";

pub(crate) fn mask_command(arguments: &[String]) -> Result<i32, String> {
    let path = values_flag(arguments, MASK_USAGE)?;
    let mask = match read_values(Path::new(&path)) {
        Ok(v) => Mask::new(&v, MARKER),
        Err(e) => {
            eprintln!("spawn mask: {e}");
            return Ok(2);
        }
    };
    if let Err(e) = mask.stream(&mut std::io::stdin().lock(), &mut std::io::stdout().lock()) {
        eprintln!("spawn mask: {e}");
        return Ok(2);
    }
    Ok(0)
}

fn hook_answer(updated: &Value) -> String {
    json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "updatedToolOutput": updated}})
        .to_string()
}

fn withheld(why: &str) -> String {
    hook_answer(&json!(format!(
        "[the tool's output was withheld: spawn mask-hook could not check it ({why})]"
    )))
}

fn mask_value(mask: &Mask, value: &Value) -> Value {
    match value {
        Value::String(t) => Value::String(mask.text(t)),
        Value::Array(xs) => Value::Array(xs.iter().map(|x| mask_value(mask, x)).collect()),
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| (mask.text(k), mask_value(mask, v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn hook_reply(path: &Path, input: std::io::Result<Vec<u8>>) -> Option<String> {
    let values = match read_values(path) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("spawn mask-hook: {e}");
            return Some(withheld("its values file cannot be used"));
        }
    };
    let Ok(input) = input else {
        return Some(withheld("its event could not be read"));
    };
    let Ok(event) = serde_json::from_slice::<Value>(&input) else {
        return Some(withheld("its event is not JSON"));
    };
    let response = event.get("tool_response")?;
    let masked = mask_value(&Mask::new(&values, MARKER), response);
    (masked != *response).then(|| hook_answer(&masked))
}

pub(crate) const HOOK_USAGE: &str = "usage: spawn mask-hook --values <file>";

pub(crate) fn hook_command(arguments: &[String]) -> Result<i32, String> {
    let path = values_flag(arguments, HOOK_USAGE)?;
    let mut input = Vec::new();
    let read = std::io::stdin()
        .lock()
        .read_to_end(&mut input)
        .map(|_| input);
    if let Some(answer) = hook_reply(Path::new(&path), read) {
        println!("{answer}");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::{hook_reply, read_values};
    use serde_json::{Value, json};
    use std::path::{Path, PathBuf};

    struct File(PathBuf);

    impl File {
        fn new(text: &str, mode: u32) -> Self {
            use std::os::unix::fs::PermissionsExt as _;
            let path = crate::storage::tests::scratch("mask").join("values");
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            Self(path)
        }
    }

    impl Drop for File {
        fn drop(&mut self) {
            if let Some(dir) = self.0.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn mask_values_validation_replacement_overlap_and_fail_closed_withhold_matrix() {
        let updated = |ans: &str| {
            serde_json::from_str::<Value>(ans).unwrap()["hookSpecificOutput"]["updatedToolOutput"]
                .clone()
        };

        // Values validation (0600 ok; mode/format/length/empty/dir/missing fail closed without echo).
        let ok = File::new(
            "# comment\nBB_ONE=made-up-value-1\nBB_ONE=made-up-value-2\n",
            0o600,
        );
        assert_eq!(read_values(&ok.0).unwrap().len(), 2);
        for (text, mode, says) in [
            ("BB_ONE=made-up-value-1\n", 0o644, "group or world access"),
            ("lower=made-up-value-1\n", 0o600, "line 1: not NAME=value"),
            ("BB_SHORT=seven77\n", 0o600, "shorter than 8"),
            ("# nothing\n", 0o600, "names no value"),
        ] {
            let f = File::new(text, mode);
            let err = read_values(&f.0).unwrap_err();
            assert!(
                err.contains(says) && !err.contains("made-up-value") && !err.contains("seven77")
            );
        }
        assert!(read_values(Path::new("/nonexistent/values")).is_err());
        let dir = crate::storage::tests::scratch("mask-dir");
        assert!(read_values(&dir).unwrap_err().ends_with(": not a file"));
        let _ = std::fs::remove_dir_all(&dir);

        // Replacement, passthrough when absent, overlap masking, and withhold on bad file/event.
        let file = File::new(
            "BB_A=made-up-AAAA-0123456789abcdefghij\nBB_C=PREFIX-made-up-AAAA\n",
            0o600,
        );
        let ev = |s: &str| {
            json!({"hook_event_name":"PostToolUse","tool_name":"Bash","tool_input":{"command":"c"},"tool_response":{"stdout":s,"stderr":"","interrupted":false}}).to_string().into_bytes()
        };
        assert_eq!(hook_reply(&file.0, Ok(ev("clean"))), None);
        let masked =
            hook_reply(&file.0, Ok(ev("PREFIX-made-up-AAAA-0123456789abcdefghij"))).unwrap();
        assert_eq!(updated(&masked)["stdout"], json!("[SECRET:BB_C]"));
        assert!(!masked.contains("0123456789"));

        let open = File::new("BB_ONE=made-up:abc/one+xyz\n", 0o644);
        for reply in [
            hook_reply(&open.0, Ok(ev("made-up:abc/one+xyz"))),
            hook_reply(&file.0, Ok(b"not json PREFIX-made-up-AAAA".to_vec())),
            hook_reply(&file.0, Err(std::io::Error::other("io"))),
        ] {
            let r = reply.expect("withheld");
            assert!(
                updated(&r).as_str().is_some_and(|t| t.contains("withheld"))
                    && !r.contains("made-up")
            );
        }
    }
}
