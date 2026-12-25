//! Pattern redaction for the private SWE dataset export. All string values
//! pass through [`redact_text`]; [`redact_value`] walks JSON values. Object
//! keys define the stable schema and are never rewritten.

use regex::{Captures, Regex};
use serde_json::{Value, json};
use std::sync::OnceLock;

/// Occurrences removed by each redaction class.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Counts {
    /// Secret assignments, bearer tokens and credentialed URLs.
    pub secrets: u64,
    /// Email addresses.
    pub emails: u64,
    /// Hostnames, IP addresses and host-keyed JSON values.
    pub hosts: u64,
    /// User home directories.
    pub home_paths: u64,
    /// Private repository URLs and SCP-like remotes.
    pub repo_urls: u64,
    /// Host-specific data and temporary paths.
    pub host_paths: u64,
}

impl Counts {
    fn add(&mut self, k: Kind) {
        match k {
            Kind::Secret => self.secrets += 1,
            Kind::Email => self.emails += 1,
            Kind::Host => self.hosts += 1,
            Kind::Home => self.home_paths += 1,
            Kind::Repo => self.repo_urls += 1,
            Kind::Path => self.host_paths += 1,
        }
    }
    /// Add all counts from another redaction pass.
    pub fn merge(&mut self, o: &Self) {
        self.secrets += o.secrets;
        self.emails += o.emails;
        self.hosts += o.hosts;
        self.home_paths += o.home_paths;
        self.repo_urls += o.repo_urls;
        self.host_paths += o.host_paths;
    }
    /// Serialize counts using the stable summary field names.
    pub fn to_json(&self) -> Value {
        json!({"secrets": self.secrets, "emails": self.emails, "network_hosts": self.hosts,
               "home_paths": self.home_paths, "repo_urls": self.repo_urls, "host_paths": self.host_paths})
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Secret,
    Email,
    Host,
    Home,
    Repo,
    Path,
}

/// Redacted text and the occurrences removed from it.
pub struct Redacted {
    /// Text with sensitive matches replaced by stable markers.
    pub text: String,
    /// Per-class replacement counts for this pass.
    pub counts: Counts,
}

const PUBLIC_HOSTS: &[&str] = &[
    "github.com",
    "gitlab.com",
    "bitbucket.org",
    "gitee.com",
    "rust-lang.org",
    "npmjs.com",
    "pypi.org",
    "crates.io",
];
const TLDS: &str = "com|org|net|edu|gov|mil|int|io|co|ai|app|dev|cloud|tech|chat|me|tv|cc|xyz|info|biz|online|site|space|website|us|uk|de|fr|jp|cn|ru|br|in|au|ca|eu|local|lan|internal|corp|home|intranet|test|example|localhost|network";
const HOST_KEYS: &[&str] = &[
    "host",
    "hostname",
    "node",
    "node_id",
    "node_name",
    "boot_id",
];
const SECRET_KEYS: &str = "authorization|x-api-key|api-key|apikey|access-token|refresh-token|token|password|passwd|secret|client-secret|private-key";

struct Rule {
    kind: Kind,
    re: Regex,
    /// When set, the match is kept unless its host is private (URL rule).
    url: bool,
    /// Validate dotted IPv4 octets / TLD allowlist in the closure.
    validate: bool,
}

fn rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let mk = |k: Kind, pat: &str, url: bool, validate: bool| Rule {
            kind: k,
            re: Regex::new(pat).expect("valid redaction regex"),
            url,
            validate,
        };
        vec![
            mk(Kind::Secret, &format!(r#"(?i)\b(?:{SECRET_KEYS})['"]?\s*[:=]\s*['"]?[A-Za-z0-9._/+\-]{{8,}}"#), false, false),
            mk(Kind::Secret, r"(?i)bearer\s+[A-Za-z0-9._\-]{12,}", false, false),
            mk(Kind::Secret, r"(?:sk-ant-api03-[A-Za-z0-9_-]{20,}|sk-[A-Za-z0-9_-]{20,}|ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|gh[ohusr]_[A-Za-z0-9]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}|glpat-[A-Za-z0-9_-]{20}|ya29\.[A-Za-z0-9_.-]{20,}|AIza[A-Za-z0-9_-]{30,}|AKIA[0-9A-Z]{16}|eyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+)", false, false),
            mk(Kind::Secret, r#"[a-z][a-z0-9+.-]*://[^/\s:@]+:[^/\s@]+@[^\s"')\]]+"#, false, false),
            mk(Kind::Repo, r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+:[A-Za-z0-9._/-]*/[A-Za-z0-9._/-]+", false, false),
            mk(Kind::Email, r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}", false, false),
            mk(Kind::Repo, r#"[a-z][a-z0-9+.-]*://[^\s"')\]]+"#, true, false),
            mk(Kind::Host, r"(?:\d{1,3}\.){3}\d{1,3}", false, true),
            mk(Kind::Host, r"(?:[0-9a-fA-F]{1,4}(?::[0-9a-fA-F]{1,4})*::[0-9a-fA-F:]*|::[0-9a-fA-F:]*)", false, true),
            mk(Kind::Host, &format!(r"[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.({TLDS})"), false, true),
            mk(Kind::Home, r#"/(?:home|Users)/[A-Za-z0-9._-]+(?:/[^\s"'`),;]*)?|/(?:data00|data01)/home/[A-Za-z0-9._-]+(?:/[^\s"'`),;]*)?"#, false, false),
            mk(Kind::Path, r#"/(?:data00|data01|data02|tmp|var/tmp|srv)(?:/[^\s"'`),;]*)?"#, false, false),
        ]
    })
}

fn marker(k: Kind) -> &'static str {
    match k {
        Kind::Secret => "[SECRET]",
        Kind::Email => "[EMAIL]",
        Kind::Host => "[HOST]",
        Kind::Home => "[HOME_PATH]",
        Kind::Repo => "[REPO_URL]",
        Kind::Path => "[HOST_PATH]",
    }
}

fn host_of(url: &str) -> String {
    let authority = url
        .split_once("://")
        .map_or(url, |(_, a)| a.split(['/', '?', '#']).next().unwrap_or(a));
    authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Replace every sensitive pattern; counts are per replaced occurrence.
pub fn redact_text(input: &str) -> Redacted {
    let mut counts = Counts::default();
    let mut text = input.to_string();
    // Public URLs are kept but shielded from later host/path rules.
    let mut kept_urls: Vec<String> = Vec::new();
    for rule in rules() {
        let re = &rule.re;
        text = re
            .replace_all(&text, |caps: &Captures| {
                let whole = caps.get(0).expect("match");
                let m = whole.as_str();
                if rule.url {
                    let h = host_of(m);
                    let public = PUBLIC_HOSTS
                        .iter()
                        .any(|p| h == *p || h.ends_with(&format!(".{p}")));
                    let secret_query = m.contains("token=")
                        || m.contains("password=")
                        || m.contains("key=")
                        || m.contains("secret=");
                    if public && !secret_query && !m.contains('@') {
                        let idx = kept_urls.len();
                        kept_urls.push(m.to_string());
                        return format!("\u{0}PUBURL{idx}\u{0}");
                    }
                    let k = if secret_query || m.contains('@') {
                        Kind::Secret
                    } else {
                        Kind::Repo
                    };
                    counts.add(k);
                    return marker(k).to_string();
                }
                if rule.validate && !host_boundary_ok(&text, m, whole.start(), whole.end()) {
                    return m.to_string();
                }
                counts.add(rule.kind);
                marker(rule.kind).to_string()
            })
            .into_owned();
    }
    if let Ok(h) = std::fs::read_to_string("/etc/hostname") {
        let h = h.trim();
        if h.len() >= 4 && !h.chars().any(char::is_whitespace) {
            let re = Regex::new(&regex::escape(h)).expect("host regex");
            text = re
                .replace_all(&text, |caps: &Captures| {
                    let whole = caps.get(0).expect("match");
                    if host_boundary_ok(&text, whole.as_str(), whole.start(), whole.end()) {
                        counts.add(Kind::Host);
                        "[HOST]".to_string()
                    } else {
                        whole.as_str().to_string()
                    }
                })
                .into_owned();
        }
    }
    for (i, url) in kept_urls.iter().enumerate() {
        text = text.replace(&format!("\u{0}PUBURL{i}\u{0}"), url);
    }
    Redacted { text, counts }
}

/// Word/separator boundaries so dotted event names (`tool.failed`) and
/// version-like numbers are not mistaken for hosts/IPs.
fn host_boundary_ok(text: &str, m: &str, start: usize, end: usize) -> bool {
    let b = text.as_bytes();
    if m.chars().all(|c| c.is_ascii_digit() || c == '.') {
        let octets = m.split('.').collect::<Vec<_>>();
        if octets.len() != 4
            || octets
                .iter()
                .any(|o| o.parse::<u32>().map_or(true, |n| n > 255))
        {
            return false;
        }
    }
    if start > 0 {
        let prev = b[start - 1];
        if prev.is_ascii_alphanumeric() || matches!(prev, b'.' | b'-' | b'@') {
            return false;
        }
    }
    if end < b.len() {
        let next = b[end];
        if next.is_ascii_alphanumeric() || matches!(next, b'_' | b'.' | b'-' | b'@') {
            return false;
        }
    }
    true
}

/// Recursively redact string values of JSON; host/secret-keyed values masked.
pub fn redact_value(value: Value) -> (Value, Counts) {
    let mut counts = Counts::default();
    (walk(value, &mut counts), counts)
}

fn walk(v: Value, c: &mut Counts) -> Value {
    match v {
        Value::String(s) => {
            let r = redact_text(&s);
            c.merge(&r.counts);
            Value::String(r.text)
        }
        Value::Array(xs) => Value::Array(xs.into_iter().map(|x| walk(x, c)).collect()),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let kl = k.to_ascii_lowercase();
                if HOST_KEYS.contains(&k.as_str()) && v.is_string() {
                    c.add(Kind::Host);
                    out.insert(k, json!("[HOST_ID]"));
                } else if SECRET_KEYS.split('|').any(|s| s == kl) && v.is_string() {
                    c.add(Kind::Secret);
                    out.insert(k, json!("[SECRET]"));
                } else {
                    out.insert(k, walk(v, c));
                }
            }
            Value::Object(out)
        }
        other => other,
    }
}
