// Shared limits and fail-closed regular expressions for the Agent Runtime wire protocol.

export const SCREEN_GUARD_RE = /^0[xX][0-9a-fA-F]{1,16}$/;
export const ASCII_CONTROL_OR_SPACE_RE = /[\u0000- \u007f-\u009f\s]/;

// `TerminalAddress::parse` -> `has_valid_terminal_segment` in
// crates/spawn-core/src/tui.rs additionally forbids `? # % \` in every
// segment (they break query/fragment/percent/backslash grammar).
export const TERMINAL_ADDRESS_FORBIDDEN_RE = /[?#%\\]/;
// Rust `MAX_TERMINAL_ADDRESS_BYTES`; Rust counts UTF-8 bytes (`str::len`),
// not UTF-16 code units.
export const MAX_TERMINAL_ADDRESS_BYTES = 256;

export const UTF8_ENCODER = new TextEncoder();
export const GUARD_MISMATCH_RE = /expected\s+(0x[0-9a-fA-F]{1,16}),\s*got\s+(0x[0-9a-fA-F]{1,16})/i;
