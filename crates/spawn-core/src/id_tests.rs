use super::*;

#[test]
fn terminal_name_for_execution_stays_within_max_label_bytes() {
    let short = ExecutionId::new("exec_1").expect("exec");
    assert_eq!(TerminalName::for_execution(&short).as_str(), "spawn-exec_1");
    let max_body = MAX_LABEL_BYTES - "spawn-".len();
    let long = ExecutionId::new(format!("exec_{}", "a".repeat(max_body))).expect("max exec");
    let terminal = TerminalName::for_execution(&long);
    assert!(terminal.as_str().len() <= MAX_LABEL_BYTES);
    assert_eq!(terminal.as_str().len(), MAX_LABEL_BYTES);
    let round_trip = TerminalName::new(terminal.as_str()).expect("valid terminal label");
    assert_eq!(round_trip, terminal);
}
