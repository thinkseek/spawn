//! The small-model endpoint `spawn serve` talks to (configured by
//! `config::feature_translate_llm_config`): one POST through `curl` with the
//! key kept in a 0600 header file, the reply text of an OpenAI- or
//! Anthropic-shaped envelope, and credential redaction. Shared by
//! feature-map translation and the read-only Side Chat.

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::config::{FeatureTranslateLlmConfig, FeatureTranslateProtocol};

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// The model's reply text from a chat completion envelope (OpenAI
/// `choices[0].message.content`, or Anthropic's joined `text` blocks).
pub(super) fn llm_text(
    protocol: FeatureTranslateProtocol,
    raw_json: &str,
) -> Result<String, String> {
    let envelope: Value =
        serde_json::from_str(raw_json).map_err(|e| format!("parse LLM response envelope: {e}"))?;
    match protocol {
        FeatureTranslateProtocol::OpenAiChat => envelope["choices"][0]["message"]["content"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| "OpenAI response missing choices[0].message.content".to_string()),
        FeatureTranslateProtocol::AnthropicMessages => {
            let blocks = envelope["content"]
                .as_array()
                .ok_or_else(|| "Anthropic response missing content array".to_string())?;
            let text: String = blocks
                .iter()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("");
            if text.is_empty() {
                return Err("Anthropic response contained no text blocks".to_string());
            }
            Ok(text)
        }
    }
}

pub(super) fn post_via_curl(
    config: &FeatureTranslateLlmConfig,
    body: &str,
) -> Result<String, String> {
    struct TempConfigGuard(PathBuf);
    impl Drop for TempConfigGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    let cfg_path = std::env::temp_dir().join(format!(
        "spawn-small-model-{}-{}.curl",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let mut cfg_contents = String::from(
        "header = \"Content-Type: application/json\"\nheader = \"Accept: application/json\"\nheader = \"Expect:\"\n",
    );
    if let Some(secret) = config.api_key.as_ref() {
        let escaped = secret
            .expose_secret()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        match config.protocol {
            FeatureTranslateProtocol::OpenAiChat => {
                let _ = writeln!(cfg_contents, "header = \"Authorization: Bearer {escaped}\"");
            }
            FeatureTranslateProtocol::AnthropicMessages => {
                let _ = writeln!(cfg_contents, "header = \"x-api-key: {escaped}\"");
            }
        }
    }
    if config.protocol == FeatureTranslateProtocol::AnthropicMessages {
        cfg_contents.push_str("header = \"anthropic-version: 2023-06-01\"\n");
    }

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&cfg_path)
        .map_err(|e| format!("create curl header config: {e}"))?;
    let _guard = TempConfigGuard(cfg_path.clone());
    file.write_all(cfg_contents.as_bytes())
        .map_err(|e| format!("write curl header config: {e}"))?;
    drop(file);

    let mut child = Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--max-time",
            "25",
            "--fail",
            "--noproxy",
            "127.0.0.1,localhost,::1",
            "-X",
            "POST",
            "--config",
        ])
        .arg(&cfg_path)
        .args(["--data-binary", "@-", &config.url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn curl: {e}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(body.as_bytes())
            .map_err(|e| format!("write request body to curl: {e}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("wait for curl: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("curl exited {}: {}", output.status, stderr.trim()));
    }
    if output.stdout.len() > MAX_RESPONSE_BYTES {
        return Err(format!("HTTP response exceeded {MAX_RESPONSE_BYTES} bytes"));
    }
    String::from_utf8(output.stdout).map_err(|e| format!("non-UTF8 curl response: {e}"))
}

/// `text` with URL passwords and `key=`/`token=`/`Bearer ` values masked.
pub(super) fn redact_credentials(text: &str) -> String {
    let mut scrubbed = crate::alerts::scrub(text);
    for marker in ["key=", "token=", "Bearer "] {
        let mut out = String::with_capacity(scrubbed.len());
        let mut rest = scrubbed.as_str();
        while let Some(at) = rest.find(marker) {
            let start = at + marker.len();
            out.push_str(&rest[..start]);
            let value = &rest[start..];
            let end = value
                .find(|c: char| c.is_whitespace() || matches!(c, '&' | '"' | '\'' | ',' | ')'))
                .unwrap_or(value.len());
            if end > 0 {
                out.push_str("***");
            }
            rest = &value[end..];
        }
        out.push_str(rest);
        scrubbed = out;
    }
    scrubbed
}
