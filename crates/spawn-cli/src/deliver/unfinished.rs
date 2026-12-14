//! Unfinished report detection: rejects draft `.spawn/report.md` files before collection.

use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    Placeholder(String),
    Pending(String),
    Draft,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Marker {
    pub(crate) line: usize,
    pub(crate) kind: Kind,
    pub(crate) text: String,
}

const QUOTED: usize = 120;

impl Marker {
    pub(crate) fn describe(&self) -> String {
        let line = self.line;
        match &self.kind {
            Kind::Placeholder(tok) => {
                format!("line {line}: the placeholder {tok} («{}»)", self.text)
            }
            Kind::Pending(word) => format!("line {line}: «{}» is only {word}", self.text),
            Kind::Draft => format!(
                "line {line}: the Outcome says it is a draft or in progress («{}»)",
                self.text
            ),
        }
    }

    pub(crate) fn record(&self) -> Value {
        let (kind, marker) = match &self.kind {
            Kind::Placeholder(tok) => ("placeholder", tok.as_str()),
            Kind::Pending(word) => ("pending", word.as_str()),
            Kind::Draft => ("draft", "draft"),
        };
        json!({"line": self.line, "kind": kind, "marker": marker, "text": self.text})
    }
}

pub(crate) fn markers(report: &str) -> Vec<Marker> {
    let (mut found, mut fence, mut outcome_first) = (Vec::new(), None::<String>, false);
    for (index, raw) in report.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = index + 1;
        let mut push = |kind: Kind| {
            found.push(Marker {
                line,
                kind,
                text: super::one_line(raw, QUOTED),
            });
        };
        if let Some(open) = &fence {
            let trimmed = raw.trim();
            let mark = open.chars().next().unwrap_or('`');
            if trimmed.len() >= open.len() && trimmed.chars().all(|c| c == mark) {
                fence = None;
            }
            continue;
        }
        if let Some(open) = opens_fence(raw) {
            fence = Some(open);
            continue;
        }
        let text = without_code_spans(raw);
        for token in placeholders(&text) {
            push(Kind::Placeholder(token));
        }
        if let Some(title) = heading(&text) {
            let title = unemphasized(plain(title));
            outcome_first = false;
            if let Some(rest) = after_word(&title.to_lowercase(), "outcome") {
                outcome_first = true;
                if says_draft(rest) {
                    push(Kind::Draft);
                }
            }
            continue;
        }
        let body = plain(&text);
        if body.is_empty() {
            continue;
        }
        let lbl = labelled(body);
        let first_of_outcome = std::mem::take(&mut outcome_first);
        let labelled_outcome = lbl.is_some_and(|(l, v)| {
            matches!(l.to_lowercase().as_str(), "outcome" | "status") && says_draft(v)
        });
        if (first_of_outcome && says_draft(body)) || labelled_outcome {
            push(Kind::Draft);
        }
        if let Some(word) =
            only_placeholder(body).or_else(|| lbl.and_then(|(_, v)| only_placeholder(v)))
        {
            push(Kind::Pending(word.to_string()));
        }
    }
    found
}

fn opens_fence(line: &str) -> Option<String> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let mark = trimmed.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let run = trimmed.len() - trimmed.trim_start_matches(mark).len();
    (run >= 3).then(|| mark.to_string().repeat(run))
}

fn without_code_spans(line: &str) -> String {
    let (mut out, mut rest) = (String::new(), line);
    while let Some(start) = rest.find('`') {
        out.push_str(&rest[..start]);
        let from = &rest[start..];
        let run = from.len() - from.trim_start_matches('`').len();
        let (ticks, body) = from.split_at(run);
        if let Some(end) = body.find(ticks) {
            out.push(' ');
            rest = &body[end + run..];
        } else {
            out.push_str(ticks);
            rest = body;
        }
    }
    out.push_str(rest);
    out
}

fn placeholders(line: &str) -> Vec<String> {
    const PREFIX: &str = "PENDING_";
    let mut tokens = Vec::new();
    for (at, _) in line.match_indices(PREFIX) {
        if line[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
        {
            continue;
        }
        let tail = &line[at + PREFIX.len()..];
        if !tail.starts_with(|c: char| c.is_ascii_uppercase()) {
            continue;
        }
        let len = tail
            .find(|c: char| !(c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
            .unwrap_or(tail.len());
        let tok = format!("{PREFIX}{}", &tail[..len]);
        if !tokens.contains(&tok) {
            tokens.push(tok);
        }
    }
    tokens
}

fn heading(line: &str) -> Option<&str> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let hashes = trimmed.len() - trimmed.trim_start_matches('#').len();
    let rest = &trimmed[hashes..];
    ((1..=6).contains(&hashes) && (rest.is_empty() || rest.starts_with([' ', '\t'])))
        .then(|| rest.trim().trim_end_matches('#').trim_end())
}

fn plain(line: &str) -> &str {
    let mut text = line.trim();
    loop {
        let before = text;
        text = text.trim_start_matches('>').trim_start();
        for bullet in ["- ", "* ", "+ ", "[ ] ", "[x] ", "[X] "] {
            text = text.strip_prefix(bullet).unwrap_or(text).trim_start();
        }
        let digits = text.len() - text.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits > 0
            && let Some(after) = text[digits..]
                .strip_prefix(". ")
                .or_else(|| text[digits..].strip_prefix(") "))
        {
            text = after.trim_start();
        }
        if text == before {
            break;
        }
    }
    text
}

fn unemphasized(text: &str) -> &str {
    text.trim_matches(|c: char| c == '*' || c == '_' || c.is_whitespace())
}

fn labelled(line: &str) -> Option<(&str, &str)> {
    let punct = |c: char| c == ':' || c == '.' || c.is_whitespace();
    for strong in ["**", "__"] {
        if let Some(inner) = line.strip_prefix(strong)
            && let Some(end) = inner.find(strong)
        {
            let label = inner[..end].trim_end_matches(punct);
            let value = inner[end + strong.len()..].trim_start_matches(punct);
            return (!label.is_empty()).then_some((label, value));
        }
    }
    let (label, value) = line.split_once(':')?;
    let words = label
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '/' | '*' | '_'));
    let label = unemphasized(label);
    (words && !label.is_empty() && label.chars().count() <= 40)
        .then_some((label, value.trim_start_matches(punct)))
}

fn only_placeholder(text: &str) -> Option<&str> {
    let word = unemphasized(unemphasized(text).trim_end_matches(['.', ':', '!']));
    let inner = word
        .strip_prefix('(')
        .and_then(|r| r.strip_suffix(')'))
        .or_else(|| word.strip_prefix('[').and_then(|r| r.strip_suffix(']')))
        .map(str::trim);
    let matched = match inner.map(str::to_lowercase) {
        Some(inner) => matches!(inner.as_str(), "pending" | "tbd" | "todo"),
        None => matches!(word.to_lowercase().as_str(), "tbd" | "todo"),
    };
    matched.then_some(word)
}

fn after_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(word)?;
    (!rest.starts_with(|c: char| c.is_alphanumeric())).then_some(rest)
}

fn says_draft(text: &str) -> bool {
    let lower = text.to_lowercase();
    let start = lower.trim_start_matches(|c: char| !c.is_alphanumeric());
    let begins = ["draft", "wip"]
        .iter()
        .any(|w| after_word(start, w).is_some())
        || [
            "in progress",
            "in-progress",
            "work in progress",
            "still in progress",
        ]
        .iter()
        .any(|w| start.starts_with(w));
    let tagged = [
        "draft",
        "wip",
        "in progress",
        "in-progress",
        "work in progress",
    ]
    .iter()
    .any(|w| lower.contains(&format!("({w})")) || lower.contains(&format!("[{w}]")));
    begins || tagged
}

#[cfg(test)]
mod tests {
    use super::{Kind, markers};

    #[test]
    fn unfinished_marker_detection_and_quoting_contract() {
        let kinds = |r: &str| {
            markers(r)
                .into_iter()
                .map(|m| (m.line, m.kind))
                .collect::<Vec<_>>()
        };
        let tpl = "## Outcome\n\ndone: ok.\n\n## What changed\n\nOne.\n\n**Results.** PENDING_RESULTS\n\n## Open issues\n\nPENDING_ISSUES\n";
        assert_eq!(
            kinds(tpl),
            [
                (9, Kind::Placeholder("PENDING_RESULTS".into())),
                (13, Kind::Placeholder("PENDING_ISSUES".into()))
            ]
        );
        assert!(
            markers(tpl)[0]
                .describe()
                .starts_with("line 9: the placeholder PENDING_RESULTS")
        );

        let draft = "## Outcome\nIn progress (draft)\n\n## What changed\n- x.rs\n\n### Results\n(pending)\n\n## Open issues\nTBD\n";
        assert_eq!(
            kinds(draft),
            [
                (2, Kind::Draft),
                (8, Kind::Pending("(pending)".into())),
                (11, Kind::Pending("TBD".into()))
            ]
        );

        for line in [
            "(pending)",
            "(Pending)",
            "[pending]",
            "- (pending)",
            "> TODO",
            "* TBD.",
            "1. todo",
            "**Results.** (pending)",
            "**Results:** TBD",
            "**Results**: (pending)",
            "Open issues: TODO",
            "_(pending)_",
        ] {
            assert!(
                matches!(
                    kinds(&format!("## Outcome\ndone\n## Results\n{line}\n")).as_slice(),
                    [(4, Kind::Pending(_))]
                ),
                "{line}"
            );
        }
        for rep in [
            "## Outcome\nDraft: running\n",
            "## Outcome\n\n**In progress**\n",
            "## Outcome\nwork in progress, tests\n",
            "## Outcome\nWIP\n",
            "## Outcome\ndone (draft)\n",
            "## Outcome (draft)\ndone\n",
            "## Outcome: in progress\n",
            "Outcome: in progress\n",
            "**Status:** draft\n",
        ] {
            assert!(kinds(rep).iter().any(|(_, k)| *k == Kind::Draft), "{rep}");
        }
        for clean in [
            "## Outcome\ndone: the draft contract is written.\n## What changed\n- `PENDING_RESULTS` and `` `TODO` ``\n```\nPENDING_X\nTBD\n```\n~~~\n(pending)\n~~~\n## Open issues\nnone\n",
            "## Outcome\ndone\n## What changed\nThe pending payout is settled; ORDER_PENDING_PAYMENT.\n## Open issues\nNone, pending review.\n",
            "## Outcome\ndone; the in-progress flag is gone.\n",
            "## Outcome\nDrafted and verified: done.\n",
        ] {
            assert_eq!(kinds(clean), [], "{clean}");
        }
        assert_eq!(
            kinds("\u{feff}## Outcome\r\nIn progress\r\n## Results\r\nTODO\r\n"),
            [(2, Kind::Draft), (4, Kind::Pending("TODO".into()))]
        );
        assert_eq!(
            markers("## Outcome\nIn progress\n")[0].record(),
            serde_json::json!({"line": 2, "kind": "draft", "marker": "draft", "text": "In progress"})
        );
    }
}
