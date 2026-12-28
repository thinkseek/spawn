use super::*;

fn line_json(extra: &str) -> String {
    format!(
        r#"{{"source":"anthropic-api","document_id":"doc-1","currency":"USD","amount":"1.25","period_start_ms":0,"period_end_ms":1000{extra}}}"#
    )
}

#[test]
fn parse_bill_json_array_injects_fallback_line_keys() {
    let raw = format!("[{},{}]", line_json(""), line_json(r#","line_key":"  ""#));
    let lines = parse_bill_json(&raw, 42).expect("parse array");
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].line_key, "line-1");
    assert_eq!(lines[1].line_key, "line-2");
    assert_eq!(lines[0].ingested_at_ms, 42);

    let object = r#"{"source":"anthropic-api","document_id":"doc-1","currency":"USD","amount":"1.25","period_start_ms":0,"period_end_ms":1000}"#;
    let lines = parse_bill_json(object, 42).expect("parse single object");
    assert_eq!(lines[0].line_key, "_total");

    let blank_object = r#"{"source":"anthropic-api","document_id":"doc-1","currency":"USD","amount":"1.25","period_start_ms":0,"period_end_ms":1000,"line_key":"  "}"#;
    let lines = parse_bill_json(blank_object, 42).expect("parse blank single object");
    assert_eq!(lines[0].line_key, "_total");

    let document = format!(
        r#"{{"source":"anthropic-api","document_id":"doc-1","currency":"USD","period_start_ms":0,"period_end_ms":1000,"lines":[{},{}]}}"#,
        line_json(r#","line_key":"  ""#),
        line_json("")
    );
    let lines = parse_bill_json(&document, 42).expect("parse document lines");
    assert_eq!(lines[0].line_key, "line-1");
    assert_eq!(lines[1].line_key, "line-2");
}
