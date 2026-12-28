use super::*;

#[test]
fn node_local_terminal_rejects_dotdot_segments() {
    assert!(validate_node_local_terminal("t7").is_ok());
    assert!(validate_node_local_terminal("t.7").is_ok());
    assert!(validate_node_local_terminal("a..b").is_err());
    assert!(validate_node_local_terminal("a/../b").is_err());
    assert!(validate_node_local_terminal("..").is_err());
}
