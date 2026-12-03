//! Strict JSON path grammar shared by `assert_json_eq` and `metric`.
//!
//! Grammar (ASCII only, deliberately smaller than JSONPath):
//!
//! ```text
//! path   := "$" segment*
//! segment := "." field | "[" digits "]"
//! field  := [A-Za-z_] [A-Za-z0-9_]*
//! digits := [0-9]+   (non-empty; no sign, no leading restriction)
//! ```
//!
//! Every path is parsed once into validated [`JsonPathToken`]s at compile
//! time; the generated Python helpers embed a byte-for-byte mirror of this
//! grammar so malformed paths can never reach a loose regex tokenizer.

/// One validated path segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonPathToken {
    /// A dot-field name (`$.name`).
    Field(String),
    /// A non-negative bracket array index (`$[0]`).
    Index(usize),
}

/// A fully parsed JSON path: the root `$` followed by zero or more tokens.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JsonPath {
    /// Validated segments in traversal order.
    pub tokens: Vec<JsonPathToken>,
}

impl JsonPath {
    /// The leaf token, if the path has at least one segment.
    #[must_use]
    pub fn leaf(&self) -> Option<&JsonPathToken> {
        self.tokens.last()
    }
}

/// Parse and validate a strict JSON path.
///
/// # Errors
/// Returns a human-readable reason when `path` does not match the grammar.
pub fn parse_json_path(path: &str) -> Result<JsonPath, String> {
    let bytes = path.as_bytes();
    if bytes.is_empty() || bytes[0] != b'$' {
        return Err("path must start with `$`".to_string());
    }
    let mut pos = 1usize;
    let mut tokens = Vec::new();

    while pos < bytes.len() {
        match bytes[pos] {
            b'.' => {
                pos += 1;
                let start = pos;
                if pos >= bytes.len() {
                    return Err("expected a field name after `.`".to_string());
                }
                if !is_field_start(bytes[pos]) {
                    return Err(format!(
                        "invalid field name at byte {pos}: field names must match [A-Za-z_][A-Za-z0-9_]*"
                    ));
                }
                pos += 1;
                while pos < bytes.len() && is_field_continue(bytes[pos]) {
                    pos += 1;
                }
                let field = std::str::from_utf8(&bytes[start..pos])
                    .map_err(|_| "field name is not valid UTF-8".to_string())?;
                tokens.push(JsonPathToken::Field(field.to_string()));
            }
            b'[' => {
                pos += 1;
                let start = pos;
                while pos < bytes.len() && bytes[pos].is_ascii_digit() {
                    pos += 1;
                }
                if pos == start {
                    return Err("expected a non-negative integer index inside `[...]`".to_string());
                }
                if pos >= bytes.len() || bytes[pos] != b']' {
                    return Err(
                        "unterminated or invalid bracket index: expected `]` after digits"
                            .to_string(),
                    );
                }
                let digits = std::str::from_utf8(&bytes[start..pos])
                    .map_err(|_| "index is not valid UTF-8".to_string())?;
                let index: usize = digits
                    .parse()
                    .map_err(|_| format!("bracket index `{digits}` is out of range for usize"))?;
                pos += 1; // consume `]`
                tokens.push(JsonPathToken::Index(index));
            }
            other => {
                return Err(format!(
                    "unexpected byte `{}` at position {pos}; expected `.field` or `[index]`",
                    char::from(other)
                ));
            }
        }
    }

    Ok(JsonPath { tokens })
}

/// A metric leaf key must be a single lowercase ASCII token `[a-z]+`.
///
/// Metric names themselves are validated separately by the checker; the
/// emitted `METRIC <name> <key>=<value>` line uses the path's leaf field as
/// the key, so spaces, underscores, digits, or bracket leaves would corrupt
/// the marker protocol.
#[must_use]
pub fn is_strict_metric_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_lowercase())
}

/// Validate a `metric ... from_json <path>` path: strict grammar plus a
/// final dot-field leaf whose key is a single `[a-z]+` token.
///
/// # Errors
/// Returns the grammar or leaf-key violation reason.
pub fn validate_metric_path(path: &str) -> Result<JsonPath, String> {
    let parsed = parse_json_path(path)?;
    match parsed.leaf() {
        Some(JsonPathToken::Field(key)) if is_strict_metric_key(key) => Ok(parsed),
        Some(JsonPathToken::Field(key)) => Err(format!(
            "metric leaf key `{key}` must be a single token matching [a-z]+"
        )),
        Some(JsonPathToken::Index(_)) => Err(
            "metric path must end in a dot-field name with a [a-z]+ key, not a bracket index"
                .to_string(),
        ),
        None => Err("metric path must name a field (e.g. `$.score`)".to_string()),
    }
}

fn is_field_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_field_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_paths() {
        let cases: &[(&str, &[JsonPathToken])] = &[
            ("$", &[]),
            ("$.score", &[JsonPathToken::Field("score".into())]),
            ("$.a_b2", &[JsonPathToken::Field("a_b2".into())]),
            ("$._private", &[JsonPathToken::Field("_private".into())]),
            ("$[0]", &[JsonPathToken::Index(0)]),
            (
                "$.items[0].id",
                &[
                    JsonPathToken::Field("items".into()),
                    JsonPathToken::Index(0),
                    JsonPathToken::Field("id".into()),
                ],
            ),
            (
                "$.a[12][3].b",
                &[
                    JsonPathToken::Field("a".into()),
                    JsonPathToken::Index(12),
                    JsonPathToken::Index(3),
                    JsonPathToken::Field("b".into()),
                ],
            ),
        ];
        for (path, expected) in cases {
            let parsed =
                parse_json_path(path).unwrap_or_else(|e| panic!("{path} should parse: {e}"));
            assert_eq!(parsed.tokens.as_slice(), *expected, "path {path}");
        }
    }

    #[test]
    fn rejects_malformed_paths() {
        let bad = [
            "",
            "foo",
            "score",
            "$.",
            "$..a",
            "$.a..b",
            "$.a[0]c",
            "$.a[]",
            "$.a[-1]",
            "$.a[",
            "$.a[0",
            "$.a[0]]",
            "$.a.b.",
            "$[",
            "$[a]",
            "$.a-b",
            "$.a b",
            "$.é",
            "$.a[999999999999999999999999999999]",
        ];
        for path in bad {
            assert!(
                parse_json_path(path).is_err(),
                "path `{path}` must be rejected"
            );
        }
    }

    #[test]
    fn metric_key_rules() {
        assert!(is_strict_metric_key("score"));
        assert!(is_strict_metric_key("duration"));
        assert!(!is_strict_metric_key(""));
        assert!(!is_strict_metric_key("score_ms"));
        assert!(!is_strict_metric_key("Score"));
        assert!(!is_strict_metric_key("score2"));
        assert!(!is_strict_metric_key("duration ms=bogus"));

        assert!(validate_metric_path("$.score").is_ok());
        // Index segments in the middle are fine; only the leaf key matters.
        assert!(validate_metric_path("$.items[0].id").is_ok());
        assert!(validate_metric_path("$.items[0]").is_err());
        assert!(validate_metric_path("$.score_ms").is_err());
        assert!(validate_metric_path("$.Score").is_err());
        assert!(validate_metric_path("$.duration ms=bogus").is_err());
        assert!(validate_metric_path("$").is_err());
    }
}
